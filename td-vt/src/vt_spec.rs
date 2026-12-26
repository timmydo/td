#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use super::*;
use crate::vt_keys as keys;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;
use td_keyboard::keyboard::{Keymap, Modifiers};

#[allow(dead_code)]
#[path = "../../engine/src/sha256.rs"]
mod migration_sha256;

const CORPUS: &[(&str, &str)] = &[
    ("color.term", include_str!("../spec/vt/color.term")),
    ("cursor.term", include_str!("../spec/vt/cursor.term")),
    ("editing.term", include_str!("../spec/vt/editing.term")),
    ("input.term", include_str!("../spec/vt/input.term")),
    (
        "libvterm-0.3.3.term",
        include_str!("../spec/vt/libvterm-0.3.3.term"),
    ),
    ("modes.term", include_str!("../spec/vt/modes.term")),
    ("parser.term", include_str!("../spec/vt/parser.term")),
    ("replies.term", include_str!("../spec/vt/replies.term")),
    ("resize.term", include_str!("../spec/vt/resize.term")),
    ("unicode.term", include_str!("../spec/vt/unicode.term")),
    ("wrapping.term", include_str!("../spec/vt/wrapping.term")),
];
const EXPECTATIONS: &str = include_str!("../spec/vt/expectations.txt");
const LIBVTERM_REPORT: &str = include_str!("../spec/vt/libvterm-0.3.3.report");
const LIBVTERM_SOURCE_MANIFEST: &str = include_str!("../tools/libvterm-0.3.3.sources");
/// The corpus's key names and their evdev codes: td's pinned keymap is what
/// turns a code and a modifier state into the chord the encoder reads, so a
/// `key` case exercises the whole path a press takes.
const KEY_NAMES: &[(&str, u32)] = &[
    ("escape", 1),
    ("1", 2),
    ("2", 3),
    ("3", 4),
    ("4", 5),
    ("5", 6),
    ("6", 7),
    ("7", 8),
    ("8", 9),
    ("9", 10),
    ("0", 11),
    ("minus", 12),
    ("equal", 13),
    ("backspace", 14),
    ("tab", 15),
    ("q", 16),
    ("w", 17),
    ("e", 18),
    ("r", 19),
    ("t", 20),
    ("y", 21),
    ("u", 22),
    ("i", 23),
    ("o", 24),
    ("p", 25),
    ("leftbracket", 26),
    ("rightbracket", 27),
    ("enter", 28),
    ("leftcontrol", 29),
    ("a", 30),
    ("s", 31),
    ("d", 32),
    ("f", 33),
    ("g", 34),
    ("h", 35),
    ("j", 36),
    ("k", 37),
    ("l", 38),
    ("semicolon", 39),
    ("apostrophe", 40),
    ("grave", 41),
    ("leftshift", 42),
    ("backslash", 43),
    ("z", 44),
    ("x", 45),
    ("c", 46),
    ("v", 47),
    ("b", 48),
    ("n", 49),
    ("m", 50),
    ("comma", 51),
    ("period", 52),
    ("slash", 53),
    ("rightshift", 54),
    ("kpasterisk", 55),
    ("leftalt", 56),
    ("space", 57),
    ("capslock", 58),
    ("f1", 59),
    ("f2", 60),
    ("f3", 61),
    ("f4", 62),
    ("f5", 63),
    ("f6", 64),
    ("f7", 65),
    ("f8", 66),
    ("f9", 67),
    ("f10", 68),
    ("numlock", 69),
    ("scrolllock", 70),
    ("kp7", 71),
    ("kp8", 72),
    ("kp9", 73),
    ("kpminus", 74),
    ("kp4", 75),
    ("kp5", 76),
    ("kp6", 77),
    ("kpplus", 78),
    ("kp1", 79),
    ("kp2", 80),
    ("kp3", 81),
    ("kp0", 82),
    ("kpperiod", 83),
    ("less", 86),
    ("f11", 87),
    ("f12", 88),
    ("kpenter", 96),
    ("rightcontrol", 97),
    ("kpslash", 98),
    ("print", 99),
    ("rightalt", 100),
    ("home", 102),
    ("up", 103),
    ("pageup", 104),
    ("left", 105),
    ("right", 106),
    ("end", 107),
    ("down", 108),
    ("pagedown", 109),
    ("insert", 110),
    ("delete", 111),
    ("mute", 113),
    ("volumedown", 114),
    ("volumeup", 115),
    ("power", 116),
    ("kpequal", 117),
    ("pause", 119),
    ("leftmeta", 125),
    ("rightmeta", 126),
    ("menu", 127),
];

/// The real modifier bits td's keymap assigns: Shift, Lock, Control, Mod1
/// (Alt), Mod2 (Num Lock) and Mod4 (Super).
const MOD_SHIFT: u32 = 1 << 0;
const MOD_CAPS: u32 = 1 << 1;
const MOD_CONTROL: u32 = 1 << 2;
const MOD_ALT: u32 = 1 << 3;
const MOD_LOGO: u32 = 1 << 6;

/// td's own keymap, the one its compositor publishes, compiled once.
fn td_keymap() -> &'static Keymap {
    static MAP: OnceLock<Keymap> = OnceLock::new();
    MAP.get_or_init(|| {
        let source = include_str!("../../td-keyboard/keymap.rs")
            .split_once("pub const XKB_KEYMAP: &str = r#\"")
            .and_then(|(_, rest)| rest.split_once("\"#;"))
            .map(|(map, _)| map)
            .unwrap_or_default();
        Keymap::parse(source).unwrap_or_else(|error| panic!("td keymap: {error}"))
    })
}

/// `press ctrl+left 2 5` and friends: what the pointer did (`press`,
/// `release` or `motion`), modifiers then a button (`left`, `middle`,
/// `right`, `wheel-up`, `wheel-down`, or `none` for motion with no button
/// held), then the zero-based row and column it did it at.
fn parse_pointer(text: &str) -> Result<Step, String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let [event, chord, row, column] = words.as_slice() else {
        return Err(format!(
            "pointer '{text}' needs an event, a button, a row and a column"
        ));
    };
    let mut modifiers = keys::PointerModifiers::default();
    let mut parts = chord.split('+').peekable();
    let mut button = None;
    while let Some(part) = parts.next() {
        let slot = match part {
            "shift" => &mut modifiers.shift,
            "alt" => &mut modifiers.alt,
            "ctrl" => &mut modifiers.control,
            _ if parts.peek().is_none() => {
                button = Some(part);
                continue;
            }
            _ => return Err(format!("pointer chord '{chord}' has an unknown modifier")),
        };
        if *slot {
            return Err(format!("pointer chord '{chord}' repeats a modifier"));
        }
        *slot = true;
    }
    let button = match button.ok_or_else(|| format!("pointer chord '{chord}' names no button"))? {
        "left" => Some(keys::Button::Left),
        "middle" => Some(keys::Button::Middle),
        "right" => Some(keys::Button::Right),
        "wheel-up" => Some(keys::Button::WheelUp),
        "wheel-down" => Some(keys::Button::WheelDown),
        "none" => None,
        other => return Err(format!("unknown pointer button '{other}'")),
    };
    let pointer = match (*event, button) {
        ("press", Some(button)) => keys::Pointer::Press(button),
        ("release", Some(button)) => keys::Pointer::Release(button),
        ("motion", button) => keys::Pointer::Motion(button),
        _ => return Err(format!("pointer '{text}' is not an event a button has")),
    };
    let at = |value: &str| {
        value
            .parse::<usize>()
            .map_err(|_| format!("pointer cell '{value}' is not a number"))
    };
    Ok(Step::Pointer(pointer, (at(row)?, at(column)?), modifiers))
}

/// `ctrl+alt+a` and friends: modifiers, then one key name.
fn parse_key(text: &str) -> Result<(u32, u32), String> {
    let mut modifiers = 0u32;
    let mut name = None;
    for part in text.split('+') {
        if part.is_empty() {
            return Err(format!("empty component in key chord '{text}'"));
        }
        let modifier = match part {
            "ctrl" => Some(MOD_CONTROL),
            "alt" => Some(MOD_ALT),
            "shift" => Some(MOD_SHIFT),
            "super" => Some(MOD_LOGO),
            "caps" => Some(MOD_CAPS),
            _ => None,
        };
        match (modifier, name) {
            (Some(_), Some(_)) => {
                return Err(format!("key chord '{text}' has a modifier after its key"));
            }
            (Some(bit), None) if modifiers & bit != 0 => {
                return Err(format!("key chord '{text}' repeats a modifier"));
            }
            (Some(bit), None) => modifiers |= bit,
            (None, None) => name = Some(part),
            (None, Some(_)) => return Err(format!("key chord '{text}' names two keys")),
        }
    }
    let name = name.ok_or_else(|| format!("key chord '{text}' names no key"))?;
    let code = KEY_NAMES
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, code)| *code)
        .ok_or_else(|| format!("unknown key '{name}'"))?;
    Ok((code, modifiers))
}

/// The chord td's keymap makes of a press, or nothing: a modifier alone, an
/// untranslated key, and a press the keymap refuses (Super held) are all
/// silent to the terminal.
fn chord_of(code: u32, modifiers: u32) -> Option<(String, Option<char>)> {
    // Caps Lock is a lock; the rest are held.
    let state = Modifiers {
        depressed: modifiers & !MOD_CAPS,
        locked: modifiers & MOD_CAPS,
        ..Modifiers::default()
    };
    td_keymap()
        .translate(code, state)
        .ok()
        .flatten()
        .map(|stroke| (stroke.chord, stroke.text))
}

const KNOWN_TAGS: &[&str] = &[
    "alternate-screen",
    "bounds",
    "charset",
    "color",
    "core",
    "editing",
    "input",
    "modes",
    "mouse",
    "replies",
    "resize",
    "scrollback",
    "utf8",
    "wrapping",
];

#[derive(Clone, Debug)]
struct Case {
    id: String,
    source: String,
    tags: Vec<String>,
    rows: usize,
    columns: usize,
    steps: Vec<Step>,
}

#[derive(Clone, Debug)]
enum Step {
    Write(Vec<u8>),
    Resize(usize, usize),
    /// One key press through td's keymap and the encoder: evdev code and
    /// real modifier masks.
    Key(u32, u32),
    /// What the pointer did at a zero-based cell, through the pointer's
    /// report encoder at the mode the case has reached.
    Pointer(keys::Pointer, (usize, usize), keys::PointerModifiers),
    Expect(Expectation),
}

#[derive(Clone, Debug)]
enum Expectation {
    Cell {
        row: usize,
        column: usize,
        cell: Cell,
    },
    Glyph {
        row: usize,
        column: usize,
        scalar: char,
    },
    Cursor {
        row: usize,
        column: usize,
        pending_wrap: bool,
    },
    History(usize),
    /// The keyboard adapter's complete generated byte stream, which is
    /// observable before the PTY writer merges it with the terminal's replies.
    Input(Vec<u8>),
    Mode {
        name: String,
        enabled: bool,
    },
    Reply(Vec<u8>),
    /// How many lines back the scrollback viewport sits, which no byte
    /// stream reports: it is td-term's own state, not the child's.
    Viewport(usize),
    Row {
        row: usize,
        text: String,
    },
    Text {
        row: usize,
        text: String,
    },
    Size {
        rows: usize,
        columns: usize,
    },
    /// The window title OSC 0 or 2 set, `None` while there is none.
    Title(Option<String>),
}

struct CaseBuilder {
    id: String,
    source: Option<String>,
    tags: Vec<String>,
    size: Option<(usize, usize)>,
    steps: Vec<Step>,
    operations: usize,
    expectations: usize,
}

impl CaseBuilder {
    fn new(id: String) -> Self {
        Self {
            id,
            source: None,
            tags: Vec::new(),
            size: None,
            steps: Vec::new(),
            operations: 0,
            expectations: 0,
        }
    }

    fn finish(self, file: &str, line: usize) -> Result<Case, String> {
        let source = self
            .source
            .ok_or_else(|| at(file, line, &format!("case {} has no source", self.id)))?;
        let (rows, columns) = self
            .size
            .ok_or_else(|| at(file, line, &format!("case {} has no size", self.id)))?;
        if self.operations == 0 {
            return Err(at(
                file,
                line,
                &format!("case {} has no operation", self.id),
            ));
        }
        if self.expectations == 0 {
            return Err(at(
                file,
                line,
                &format!("case {} has no expectation", self.id),
            ));
        }
        if self.tags.is_empty() {
            return Err(at(
                file,
                line,
                &format!("case {} has no feature tags", self.id),
            ));
        }
        let mut active_size = (rows, columns);
        for step in &self.steps {
            match step {
                Step::Resize(next_rows, next_columns) => {
                    active_size = (*next_rows, *next_columns);
                }
                Step::Expect(expectation) => {
                    validate_expectation_bounds(expectation, active_size.0, active_size.1)
                        .map_err(|error| at(file, line, &format!("case {}: {error}", self.id)))?;
                }
                Step::Write(_) | Step::Key(_, _) | Step::Pointer(..) => {}
            }
        }
        Ok(Case {
            id: self.id,
            source,
            tags: self.tags,
            rows,
            columns,
            steps: self.steps,
        })
    }
}

fn validate_expectation_bounds(
    expectation: &Expectation,
    rows: usize,
    columns: usize,
) -> Result<(), String> {
    match expectation {
        Expectation::Cell { row, column, .. }
        | Expectation::Glyph { row, column, .. }
        | Expectation::Cursor { row, column, .. } => {
            if *row >= rows || *column >= columns {
                return Err(format!(
                    "expectation coordinate {row},{column} escapes {rows}x{columns}"
                ));
            }
        }
        Expectation::Row { row, text } | Expectation::Text { row, text } => {
            if *row >= rows {
                return Err(format!("expectation row {row} escapes {rows}x{columns}"));
            }
            let width = text.chars().count();
            if width != columns {
                return Err(format!(
                    "row expectation has {width} cells for a {columns}-column grid"
                ));
            }
        }
        Expectation::History(_)
        | Expectation::Input(_)
        | Expectation::Mode { .. }
        | Expectation::Reply(_)
        | Expectation::Viewport(_)
        | Expectation::Size { .. }
        | Expectation::Title(_) => {}
    }
    Ok(())
}

fn at(file: &str, line: usize, message: &str) -> String {
    format!("{file}:{line}: {message}")
}

fn word(input: &str) -> Option<(&str, &str)> {
    let input = input.trim_start();
    let split = input.find(char::is_whitespace).unwrap_or(input.len());
    let head = input.get(..split)?;
    let tail = input.get(split..)?.trim_start();
    Some((head, tail))
}

fn parse_usize(file: &str, line: usize, value: &str, what: &str) -> Result<usize, String> {
    value
        .parse::<usize>()
        .map_err(|_| at(file, line, &format!("invalid {what} {value:?}")))
}

fn parse_pair(file: &str, line: usize, input: &str, what: &str) -> Result<(usize, usize), String> {
    let (first, rest) =
        word(input).ok_or_else(|| at(file, line, &format!("{what} requires two integers")))?;
    let (second, trailing) =
        word(rest).ok_or_else(|| at(file, line, &format!("{what} requires two integers")))?;
    if !trailing.is_empty() {
        return Err(at(
            file,
            line,
            &format!("{what} has trailing input {trailing:?}"),
        ));
    }
    Ok((
        parse_usize(file, line, first, what)?,
        parse_usize(file, line, second, what)?,
    ))
}

fn scalar_bytes(scalar: char, output: &mut Vec<u8>) {
    let mut encoded = [0u8; 4];
    output.extend_from_slice(scalar.encode_utf8(&mut encoded).as_bytes());
}

fn decode_literal_body(file: &str, line: usize, body: &str) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    let mut chars = body.chars();
    while let Some(scalar) = chars.next() {
        if scalar != '\\' {
            scalar_bytes(scalar, &mut output);
            continue;
        }
        let escaped = chars
            .next()
            .ok_or_else(|| at(file, line, "literal ends in a backslash"))?;
        match escaped {
            '\\' => output.push(b'\\'),
            '"' => output.push(b'"'),
            '0' => output.push(0),
            'e' => output.push(0x1b),
            'n' => output.push(b'\n'),
            'r' => output.push(b'\r'),
            't' => output.push(b'\t'),
            'x' => {
                let high = chars
                    .next()
                    .and_then(|value| value.to_digit(16))
                    .ok_or_else(|| at(file, line, "\\x requires two hexadecimal digits"))?;
                let low = chars
                    .next()
                    .and_then(|value| value.to_digit(16))
                    .ok_or_else(|| at(file, line, "\\x requires two hexadecimal digits"))?;
                let value = high
                    .checked_mul(16)
                    .and_then(|value| value.checked_add(low))
                    .and_then(|value| u8::try_from(value).ok())
                    .ok_or_else(|| at(file, line, "hexadecimal escape is not a byte"))?;
                output.push(value);
            }
            _ => return Err(at(file, line, &format!("unsupported escape \\{escaped}"))),
        }
    }
    Ok(output)
}

fn literal_prefix<'a>(
    file: &str,
    line: usize,
    input: &'a str,
    bytes: bool,
) -> Result<(Vec<u8>, &'a str), String> {
    let input = input.trim_start();
    let prefix = if bytes { "b\"" } else { "\"" };
    let body_start = prefix.len();
    if !input.starts_with(prefix) {
        return Err(at(
            file,
            line,
            &format!("expected {} literal", if bytes { "byte" } else { "text" }),
        ));
    }
    let body = input
        .get(body_start..)
        .ok_or_else(|| at(file, line, "literal prefix escaped input"))?;
    let mut escaped = false;
    let mut closing = None;
    for (offset, scalar) in body.char_indices() {
        if escaped {
            escaped = false;
        } else if scalar == '\\' {
            escaped = true;
        } else if scalar == '"' {
            closing = Some(offset);
            break;
        }
    }
    let closing = closing.ok_or_else(|| at(file, line, "unterminated literal"))?;
    let encoded = body
        .get(..closing)
        .ok_or_else(|| at(file, line, "literal body escaped input"))?;
    let trailing = body
        .get(closing.saturating_add(1)..)
        .ok_or_else(|| at(file, line, "literal end escaped input"))?
        .trim_start();
    Ok((decode_literal_body(file, line, encoded)?, trailing))
}

fn text_literal(file: &str, line: usize, input: &str) -> Result<String, String> {
    let (bytes, trailing) = literal_prefix(file, line, input, false)?;
    if !trailing.is_empty() {
        return Err(at(
            file,
            line,
            &format!("text literal has trailing input {trailing:?}"),
        ));
    }
    String::from_utf8(bytes).map_err(|_| at(file, line, "text literal is not UTF-8"))
}

fn byte_literal(file: &str, line: usize, input: &str) -> Result<Vec<u8>, String> {
    let (bytes, trailing) = literal_prefix(file, line, input, true)?;
    if !trailing.is_empty() {
        return Err(at(
            file,
            line,
            &format!("byte literal has trailing input {trailing:?}"),
        ));
    }
    Ok(bytes)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('/')
        && id.chars().all(|scalar| {
            scalar.is_ascii_lowercase()
                || scalar.is_ascii_digit()
                || matches!(scalar, '/' | '-' | '_' | '.')
        })
}

fn parse_source(file: &str, line: usize, input: &str) -> Result<String, String> {
    if input == "td" {
        return Ok("td".into());
    }
    let source = text_literal(file, line, input)?;
    if source.is_empty() {
        return Err(at(file, line, "source may not be empty"));
    }
    Ok(source)
}

fn parse_tags(file: &str, line: usize, input: &str) -> Result<Vec<String>, String> {
    let mut tags = Vec::new();
    for tag in input.split_whitespace() {
        if !KNOWN_TAGS.contains(&tag) {
            return Err(at(file, line, &format!("unknown feature tag {tag:?}")));
        }
        if tags.iter().any(|existing| existing == tag) {
            return Err(at(file, line, &format!("duplicate feature tag {tag:?}")));
        }
        tags.push(tag.to_string());
    }
    if tags.is_empty() {
        return Err(at(file, line, "tags requires at least one feature tag"));
    }
    Ok(tags)
}

fn parse_color(file: &str, line: usize, input: &str) -> Result<Color, String> {
    if input == "default" {
        return Ok(Color::Default);
    }
    if let Some(value) = input.strip_prefix("indexed:") {
        let index = value
            .parse::<u8>()
            .map_err(|_| at(file, line, &format!("invalid indexed color {input:?}")))?;
        return Ok(Color::Indexed(index));
    }
    if let Some(value) = input.strip_prefix("rgb:") {
        if value.len() != 6 || !value.chars().all(|scalar| scalar.is_ascii_hexdigit()) {
            return Err(at(file, line, &format!("invalid RGB color {input:?}")));
        }
        let component = |range: std::ops::Range<usize>| -> Result<u8, String> {
            let digits = value
                .get(range)
                .ok_or_else(|| at(file, line, "RGB component escaped color"))?;
            u8::from_str_radix(digits, 16)
                .map_err(|_| at(file, line, &format!("invalid RGB color {input:?}")))
        };
        return Ok(Color::Rgb(
            component(0..2)?,
            component(2..4)?,
            component(4..6)?,
        ));
    }
    Err(at(file, line, &format!("invalid color {input:?}")))
}

fn parse_attributes(file: &str, line: usize, input: &str) -> Result<Attributes, String> {
    let mut attributes = Attributes::default();
    if input == "none" {
        return Ok(attributes);
    }
    let mut seen = BTreeSet::new();
    for name in input.split(',') {
        if !seen.insert(name) {
            return Err(at(file, line, &format!("duplicate attribute {name:?}")));
        }
        let underline = match name {
            "underline" => Some(Underline::Single),
            "double-underline" => Some(Underline::Double),
            "curly-underline" => Some(Underline::Curly),
            "dotted-underline" => Some(Underline::Dotted),
            "dashed-underline" => Some(Underline::Dashed),
            _ => None,
        };
        if let Some(underline) = underline {
            if attributes.underline != Underline::None {
                return Err(at(file, line, "a cell has one underline style"));
            }
            attributes.underline = underline;
            continue;
        }
        match name {
            "bold" => attributes.bold = true,
            "faint" => attributes.faint = true,
            "italic" => attributes.italic = true,
            "inverse" => attributes.inverse = true,
            "strike" => attributes.strike = true,
            _ => return Err(at(file, line, &format!("unknown attribute {name:?}"))),
        }
    }
    Ok(attributes)
}

fn parse_cell(file: &str, line: usize, input: &str) -> Result<Expectation, String> {
    let (row, rest) = word(input).ok_or_else(|| at(file, line, "cell requires row and column"))?;
    let (column, rest) =
        word(rest).ok_or_else(|| at(file, line, "cell requires row and column"))?;
    let row = parse_usize(file, line, row, "cell row")?;
    let column = parse_usize(file, line, column, "cell column")?;
    let (encoded, trailing) = literal_prefix(file, line, rest, false)?;
    let text =
        String::from_utf8(encoded).map_err(|_| at(file, line, "cell scalar is not UTF-8"))?;
    let mut scalars = text.chars();
    let scalar = scalars
        .next()
        .ok_or_else(|| at(file, line, "cell requires one scalar"))?;
    if scalars.next().is_some() {
        return Err(at(file, line, "cell requires exactly one scalar"));
    }
    let mut foreground = None;
    let mut background = None;
    let mut underline = None;
    let mut attributes = None;
    for option in trailing.split_whitespace() {
        if let Some(value) = option.strip_prefix("fg=") {
            if foreground
                .replace(parse_color(file, line, value)?)
                .is_some()
            {
                return Err(at(file, line, "cell repeats fg"));
            }
        } else if let Some(value) = option.strip_prefix("bg=") {
            if background
                .replace(parse_color(file, line, value)?)
                .is_some()
            {
                return Err(at(file, line, "cell repeats bg"));
            }
        } else if let Some(value) = option.strip_prefix("ul=") {
            if underline.replace(parse_color(file, line, value)?).is_some() {
                return Err(at(file, line, "cell repeats ul"));
            }
        } else if let Some(value) = option.strip_prefix("attrs=") {
            if attributes
                .replace(parse_attributes(file, line, value)?)
                .is_some()
            {
                return Err(at(file, line, "cell repeats attrs"));
            }
        } else {
            return Err(at(file, line, &format!("unknown cell option {option:?}")));
        }
    }
    let mut attributes = attributes.ok_or_else(|| at(file, line, "cell requires attrs="))?;
    attributes.foreground = foreground.ok_or_else(|| at(file, line, "cell requires fg="))?;
    attributes.background = background.ok_or_else(|| at(file, line, "cell requires bg="))?;
    // Optional: most cases have no underline color to state.
    attributes.underline_color = underline.unwrap_or(Color::Default);
    Ok(Expectation::Cell {
        row,
        column,
        cell: Cell { scalar, attributes },
    })
}

fn parse_glyph(file: &str, line: usize, input: &str) -> Result<Expectation, String> {
    let (row, rest) = word(input).ok_or_else(|| at(file, line, "glyph requires row and column"))?;
    let (column, rest) =
        word(rest).ok_or_else(|| at(file, line, "glyph requires row and column"))?;
    let (encoded, trailing) = literal_prefix(file, line, rest, false)?;
    if !trailing.is_empty() {
        return Err(at(file, line, "glyph has trailing input"));
    }
    let text =
        String::from_utf8(encoded).map_err(|_| at(file, line, "glyph scalar is not UTF-8"))?;
    let mut scalars = text.chars();
    let scalar = scalars
        .next()
        .ok_or_else(|| at(file, line, "glyph requires one scalar"))?;
    if scalars.next().is_some() {
        return Err(at(file, line, "glyph requires exactly one scalar"));
    }
    Ok(Expectation::Glyph {
        row: parse_usize(file, line, row, "glyph row")?,
        column: parse_usize(file, line, column, "glyph column")?,
        scalar,
    })
}

fn parse_expectation(file: &str, line: usize, input: &str) -> Result<Expectation, String> {
    let (kind, rest) = word(input).ok_or_else(|| at(file, line, "expect requires a kind"))?;
    match kind {
        "cell" => parse_cell(file, line, rest),
        "glyph" => parse_glyph(file, line, rest),
        "cursor" => {
            let (row, rest) =
                word(rest).ok_or_else(|| at(file, line, "cursor requires row and column"))?;
            let (column, trailing) =
                word(rest).ok_or_else(|| at(file, line, "cursor requires row and column"))?;
            let pending_wrap = match trailing {
                "" => false,
                "pending-wrap" => true,
                _ => {
                    return Err(at(
                        file,
                        line,
                        &format!("invalid cursor suffix {trailing:?}"),
                    ));
                }
            };
            Ok(Expectation::Cursor {
                row: parse_usize(file, line, row, "cursor row")?,
                column: parse_usize(file, line, column, "cursor column")?,
                pending_wrap,
            })
        }
        "history" => Ok(Expectation::History(parse_usize(
            file,
            line,
            rest,
            "history cell count",
        )?)),
        "viewport" => Ok(Expectation::Viewport(parse_usize(
            file,
            line,
            rest,
            "viewport line count",
        )?)),
        "mode" => {
            let (name, enabled) =
                word(rest).ok_or_else(|| at(file, line, "mode requires a name and state"))?;
            let enabled = match enabled {
                "on" => true,
                "off" => false,
                _ => return Err(at(file, line, "mode state must be on or off")),
            };
            if !matches!(
                name,
                "alternate-screen"
                    | "application-cursor"
                    | "autowrap"
                    | "cursor-visible"
                    | "origin"
                    | "mouse-press"
                    | "mouse-click"
                    | "mouse-drag"
                    | "mouse-motion"
                    | "mouse-sgr"
            ) {
                return Err(at(file, line, &format!("unknown mode {name:?}")));
            }
            Ok(Expectation::Mode {
                name: name.to_string(),
                enabled,
            })
        }
        "input" => Ok(Expectation::Input(byte_literal(file, line, rest)?)),
        "reply" => Ok(Expectation::Reply(byte_literal(file, line, rest)?)),
        "row" => {
            let (row, text) =
                word(rest).ok_or_else(|| at(file, line, "row requires an index and text"))?;
            Ok(Expectation::Row {
                row: parse_usize(file, line, row, "row index")?,
                text: text_literal(file, line, text)?,
            })
        }
        "text" => {
            let (row, text) =
                word(rest).ok_or_else(|| at(file, line, "text requires an index and text"))?;
            Ok(Expectation::Text {
                row: parse_usize(file, line, row, "text row index")?,
                text: text_literal(file, line, text)?,
            })
        }
        "size" => {
            let (rows, columns) = parse_pair(file, line, rest, "size expectation")?;
            Ok(Expectation::Size { rows, columns })
        }
        // An empty title is no title, so it has one spelling, `none`.
        "title" if rest == "none" => Ok(Expectation::Title(None)),
        "title" => match text_literal(file, line, rest)? {
            text if text.is_empty() => Err(at(file, line, "an empty title is `title none`")),
            text => Ok(Expectation::Title(Some(text))),
        },
        _ => Err(at(
            file,
            line,
            &format!("unknown expectation kind {kind:?}"),
        )),
    }
}

fn parse_file(file: &str, input: &str) -> Result<Vec<Case>, String> {
    let mut cases = Vec::new();
    let mut current: Option<CaseBuilder> = None;
    for (offset, raw) in input.lines().enumerate() {
        let line = offset.saturating_add(1);
        let text = raw.trim();
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        if let Some(id) = text.strip_prefix("case ") {
            if current.is_some() {
                return Err(at(file, line, "nested case"));
            }
            if !valid_id(id) {
                return Err(at(file, line, &format!("invalid case id {id:?}")));
            }
            current = Some(CaseBuilder::new(id.to_string()));
            continue;
        }
        if text == "end" {
            let builder = current
                .take()
                .ok_or_else(|| at(file, line, "end outside a case"))?;
            cases.push(builder.finish(file, line)?);
            continue;
        }
        let builder = current
            .as_mut()
            .ok_or_else(|| at(file, line, "content outside a case"))?;
        if let Some(source) = text.strip_prefix("source ") {
            if builder.source.is_some() {
                return Err(at(file, line, "duplicate source"));
            }
            if builder.size.is_some() {
                return Err(at(file, line, "source must precede size"));
            }
            builder.source = Some(parse_source(file, line, source)?);
        } else if let Some(tags) = text.strip_prefix("tags ") {
            if !builder.tags.is_empty() {
                return Err(at(file, line, "duplicate tags"));
            }
            if builder.size.is_some() {
                return Err(at(file, line, "tags must precede size"));
            }
            builder.tags = parse_tags(file, line, tags)?;
        } else if let Some(size) = text.strip_prefix("size ") {
            if builder.size.is_some() {
                return Err(at(file, line, "duplicate size"));
            }
            let (rows, columns) = parse_pair(file, line, size, "size")?;
            checked_cell_count(rows, columns).map_err(|error| at(file, line, &error.message()))?;
            builder.size = Some((rows, columns));
        } else if let Some(bytes) = text.strip_prefix("write ") {
            if builder.size.is_none() {
                return Err(at(file, line, "write precedes size"));
            }
            builder
                .steps
                .push(Step::Write(byte_literal(file, line, bytes)?));
            builder.operations += 1;
        } else if let Some(chord) = text.strip_prefix("key ") {
            if builder.size.is_none() {
                return Err(at(file, line, "key precedes size"));
            }
            let (code, modifiers) =
                parse_key(chord.trim()).map_err(|error| at(file, line, &error))?;
            builder.steps.push(Step::Key(code, modifiers));
            builder.operations += 1;
        } else if let Some(pointer) = text.strip_prefix("pointer ") {
            if builder.size.is_none() {
                return Err(at(file, line, "pointer precedes size"));
            }
            let step = parse_pointer(pointer.trim()).map_err(|error| at(file, line, &error))?;
            builder.steps.push(step);
            builder.operations += 1;
        } else if let Some(size) = text.strip_prefix("resize ") {
            if builder.size.is_none() {
                return Err(at(file, line, "resize precedes size"));
            }
            let (rows, columns) = parse_pair(file, line, size, "resize")?;
            checked_cell_count(rows, columns).map_err(|error| at(file, line, &error.message()))?;
            builder.steps.push(Step::Resize(rows, columns));
            builder.operations += 1;
        } else if let Some(expectation) = text.strip_prefix("expect ") {
            if builder.size.is_none() {
                return Err(at(file, line, "expectation precedes size"));
            }
            builder
                .steps
                .push(Step::Expect(parse_expectation(file, line, expectation)?));
            builder.expectations += 1;
        } else {
            return Err(at(file, line, &format!("unknown statement {text:?}")));
        }
    }
    if let Some(builder) = current {
        return Err(at(
            file,
            input.lines().count().saturating_add(1),
            &format!("unterminated case {}", builder.id),
        ));
    }
    if cases.is_empty() {
        return Err(at(file, 1, "file contains no cases"));
    }
    Ok(cases)
}

fn corpus() -> Result<Vec<Case>, String> {
    let mut cases = Vec::new();
    let mut ids = BTreeMap::new();
    for (file, input) in CORPUS {
        for case in parse_file(file, input)? {
            if let Some(previous) = ids.insert(case.id.clone(), *file) {
                return Err(format!(
                    "{file}: duplicate case id {} already defined in {previous}",
                    case.id
                ));
            }
            cases.push(case);
        }
    }
    Ok(cases)
}

#[derive(Clone, Copy)]
enum Chunking {
    Whole,
    Bytes,
    Split { operation: usize, at: usize },
    Random { round: u64 },
}

fn feed_random(terminal: &mut Terminal, bytes: &[u8], seed: &mut u64) {
    let mut offset = 0usize;
    while offset < bytes.len() {
        *seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let width = usize::try_from((*seed >> 32) % 8)
            .unwrap_or(0)
            .saturating_add(1);
        let end = offset.saturating_add(width).min(bytes.len());
        if let Some(chunk) = bytes.get(offset..end) {
            terminal.feed(chunk);
        }
        offset = end;
    }
}

fn feed_operation(
    terminal: &mut Terminal,
    bytes: &[u8],
    operation: usize,
    chunking: Chunking,
    seed: &mut u64,
) {
    match chunking {
        Chunking::Whole => terminal.feed(bytes),
        Chunking::Bytes => {
            for byte in bytes {
                terminal.feed(std::slice::from_ref(byte));
            }
        }
        Chunking::Split {
            operation: selected,
            at,
        } if operation == selected => {
            if let Some(first) = bytes.get(..at.min(bytes.len())) {
                terminal.feed(first);
            }
            if let Some(second) = bytes.get(at.min(bytes.len())..) {
                terminal.feed(second);
            }
        }
        Chunking::Split { .. } => terminal.feed(bytes),
        Chunking::Random { round } => {
            *seed ^= round.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            feed_random(terminal, bytes, seed);
        }
    }
}

/// A clear retires the numbering as well as the lines. Both halves matter:
/// the count so a fresh anchor is relative to the new history, the epoch so
/// an old one cannot come back into range as that count grows.
#[test]
fn clearing_history_restarts_the_count_in_a_new_numbering() {
    let mut terminal = Terminal::new(2, 4).unwrap();
    terminal.feed(b"1\r\n2\r\n3\r\n4");
    let epoch = terminal.history_epoch();
    assert!(terminal.history_pushed() > 0);
    terminal.feed(b"\x1bc");
    assert_eq!(terminal.history_pushed(), 0);
    assert_eq!(terminal.history_epoch(), epoch + 1);
    // `CSI 3 J` drops the saved lines without resetting the screen, and is
    // the same retirement.
    terminal.feed(b"5\r\n6\r\n7\r\n8");
    assert!(terminal.history_pushed() > 0);
    terminal.feed(b"\x1b[3J");
    assert_eq!(terminal.history_pushed(), 0);
    assert_eq!(terminal.history_epoch(), epoch + 2);
}

/// A push the ceilings refuse is not a line, so it is not counted either.
#[test]
fn a_refused_push_does_not_count_as_a_line() {
    let mut history = History::new_in(&Alloc::new(2), false).unwrap();
    history.push_line(&[Cell::blank(Attributes::default()); 4], 0, (4, 4), false);
    assert_eq!(history.lines.len(), 0);
    assert_eq!(history.pushed, 0);
}

/// The three numbers a viewport reads, as the model reports them.
fn scrollback(terminal: &Terminal) -> keys::Scrollback {
    keys::Scrollback {
        epoch: terminal.history_epoch(),
        pushed: terminal.history_pushed(),
        lines: terminal.history_lines(),
    }
}

fn check_expectation(
    case: &Case,
    terminal: &Terminal,
    input: &[u8],
    viewport: &keys::Viewport,
    expected: &Expectation,
) -> Result<(), String> {
    let failure = |detail: String| format!("{}: {detail}", case.id);
    match expected {
        Expectation::Input(expected) => {
            if input != expected {
                return Err(failure(format!(
                    "input: expected {expected:?}, got {input:?}"
                )));
            }
        }
        Expectation::Cell { row, column, cell } => {
            let actual = terminal.cell(*row, *column);
            if actual != Some(*cell) {
                return Err(failure(format!(
                    "cell {row},{column}: expected {cell:?}, got {actual:?}"
                )));
            }
        }
        Expectation::Glyph {
            row,
            column,
            scalar,
        } => {
            let actual = terminal.cell(*row, *column).map(|cell| cell.scalar);
            if actual != Some(*scalar) {
                return Err(failure(format!(
                    "glyph {row},{column}: expected {scalar:?}, got {actual:?}"
                )));
            }
        }
        Expectation::Cursor {
            row,
            column,
            pending_wrap,
        } => {
            let actual = terminal.cursor();
            if actual != (*row, *column, *pending_wrap) {
                return Err(failure(format!(
                    "cursor: expected ({row},{column},{pending_wrap}), got {actual:?}"
                )));
            }
        }
        Expectation::History(expected) => {
            let actual = terminal.history_cells();
            if actual != *expected {
                return Err(failure(format!(
                    "history: expected {expected} cells, got {actual}"
                )));
            }
        }
        Expectation::Viewport(expected) => {
            let actual = viewport.offset(scrollback(terminal));
            if actual != *expected {
                return Err(failure(format!(
                    "viewport: expected {expected} lines back, got {actual}"
                )));
            }
        }
        Expectation::Mode { name, enabled } => {
            let actual = terminal.mode(name);
            if actual != Some(*enabled) {
                return Err(failure(format!(
                    "mode {name}: expected {enabled}, got {actual:?}"
                )));
            }
        }
        Expectation::Reply(expected) => {
            if terminal.replies() != expected {
                return Err(failure(format!(
                    "reply: expected {expected:?}, got {:?}",
                    terminal.replies()
                )));
            }
        }
        Expectation::Row { row, text } => {
            let actual = terminal.row_text(*row).map_err(failure)?;
            if actual != *text {
                return Err(failure(format!(
                    "row {row}: expected {text:?}, got {actual:?}"
                )));
            }
            for (column, scalar) in text.chars().enumerate() {
                let expected = Cell {
                    scalar,
                    attributes: Attributes::default(),
                };
                let actual = terminal.cell(*row, column);
                if actual != Some(expected) {
                    return Err(failure(format!(
                        "row {row} cell {column}: expected {expected:?}, got {actual:?}"
                    )));
                }
            }
        }
        Expectation::Text { row, text } => {
            let actual = terminal.row_text(*row).map_err(failure)?;
            if actual != *text {
                return Err(failure(format!(
                    "text {row}: expected {text:?}, got {actual:?}"
                )));
            }
        }
        Expectation::Size { rows, columns } => {
            if terminal.rows() != *rows || terminal.columns() != *columns {
                return Err(failure(format!(
                    "size: expected {rows}x{columns}, got {}x{}",
                    terminal.rows(),
                    terminal.columns()
                )));
            }
        }
        Expectation::Title(expected) => {
            if terminal.title() != expected.as_deref() {
                return Err(failure(format!(
                    "title: expected {expected:?}, got {:?}",
                    terminal.title()
                )));
            }
        }
    }
    Ok(())
}

fn case_seed(case: &Case) -> u64 {
    let mut seed = 0xcbf2_9ce4_8422_2325u64;
    for byte in case.id.as_bytes() {
        seed ^= u64::from(*byte);
        seed = seed.wrapping_mul(0x100_0000_01b3);
    }
    seed
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Gap {
    case: String,
    expectation: usize,
}

impl Gap {
    fn display(&self) -> String {
        format!("{} expectation {}", self.case, self.expectation)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Mismatch {
    gap: Gap,
    detail: String,
}

#[derive(Debug, Eq, PartialEq)]
struct CaseRun {
    terminal: Terminal,
    input: Vec<u8>,
    mismatches: Vec<Mismatch>,
}

fn run_case(case: &Case, chunking: Chunking) -> Result<CaseRun, String> {
    let mut terminal = Terminal::new(case.rows, case.columns)?;
    terminal.screen_mut().damaged_rows.fill(false);
    let mut operation = 0usize;
    let mut expectation = 0usize;
    let mut seed = case_seed(case);
    let mut mismatches = Vec::new();
    let mut input = Vec::new();
    let mut viewport = keys::Viewport::new();
    for step in &case.steps {
        match step {
            Step::Write(bytes) => {
                feed_operation(&mut terminal, bytes, operation, chunking, &mut seed);
                assert_terminal_invariants(&terminal);
                operation += 1;
            }
            Step::Resize(rows, columns) => {
                terminal.resize(*rows, *columns)?;
                assert_terminal_invariants(&terminal);
                operation += 1;
            }
            // The adapter reads the mode the terminal is in now, which is what
            // makes an application-cursor case observable from one stream.
            // It reads the viewport for the same reason: End has two meanings
            // and which one it has is the state at the moment of the press.
            Step::Key(code, modifiers) => {
                let modes = keys::Modes {
                    application_cursor: terminal.mode("application-cursor") == Some(true),
                };
                let history = scrollback(&terminal);
                let action = match chord_of(*code, *modifiers) {
                    Some((chord, text)) => {
                        keys::action(&chord, text, modes, viewport.viewing(history))
                    }
                    None => keys::Action::Silent,
                };
                if let keys::Action::Bytes(sequence) = action {
                    input.extend_from_slice(sequence.as_slice());
                }
                viewport.apply(&action, terminal.rows(), history);
                operation += 1;
            }
            // Read at the mode the child last set, as the key's modes are.
            Step::Pointer(event, at, modifiers) => {
                if let Some(report) = keys::report(*event, *at, *modifiers, terminal.mouse()) {
                    input.extend_from_slice(report.as_slice());
                }
                operation += 1;
            }
            Step::Expect(expected) => {
                expectation = expectation.saturating_add(1);
                if let Err(error) = check_expectation(case, &terminal, &input, &viewport, expected)
                {
                    mismatches.push(Mismatch {
                        gap: Gap {
                            case: case.id.clone(),
                            expectation,
                        },
                        detail: error,
                    });
                }
            }
        }
    }
    Ok(CaseRun {
        terminal,
        input,
        mismatches,
    })
}

fn parse_expectations(input: &str) -> Result<BTreeSet<Gap>, String> {
    let mut xfails = BTreeSet::new();
    for (offset, raw) in input.lines().enumerate() {
        let line = offset.saturating_add(1);
        let text = raw.trim();
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        let Some(disposition) = text.strip_prefix("xfail ") else {
            return Err(format!(
                "expectations.txt:{line}: unknown disposition {text:?}"
            ));
        };
        let Some((id, expectation)) = disposition.rsplit_once(" expectation ") else {
            return Err(format!(
                "expectations.txt:{line}: xfail requires a case and expectation"
            ));
        };
        if !valid_id(id) {
            return Err(format!("expectations.txt:{line}: invalid case id {id:?}"));
        }
        let expectation = expectation
            .parse::<usize>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| format!("expectations.txt:{line}: invalid expectation index"))?;
        let gap = Gap {
            case: id.to_string(),
            expectation,
        };
        if !xfails.insert(gap) {
            return Err(format!(
                "expectations.txt:{line}: duplicate xfail {disposition:?}"
            ));
        }
    }
    Ok(xfails)
}

fn expectation_inventory(cases: &[Case]) -> BTreeSet<Gap> {
    let mut inventory = BTreeSet::new();
    for case in cases {
        let mut expectation = 0usize;
        for step in &case.steps {
            if matches!(step, Step::Expect(_)) {
                expectation = expectation.saturating_add(1);
                inventory.insert(Gap {
                    case: case.id.clone(),
                    expectation,
                });
            }
        }
    }
    inventory
}

fn grade(cases: &[Case], xfails: &BTreeSet<Gap>) -> Result<(), String> {
    let inventory = expectation_inventory(cases);
    let mut actual = BTreeSet::new();
    let mut failures = Vec::new();
    for case in cases {
        match run_case(case, Chunking::Whole) {
            Ok(run) => {
                for mismatch in run.mismatches {
                    actual.insert(mismatch.gap.clone());
                    if !xfails.contains(&mismatch.gap) {
                        failures.push(format!(
                            "unexpected failure {}: {}",
                            mismatch.gap.display(),
                            mismatch.detail
                        ));
                    }
                }
            }
            Err(error) => failures.push(error),
        }
    }
    for stale in xfails.difference(&inventory) {
        failures.push(format!("stale xfail {}", stale.display()));
    }
    for xpass in xfails.intersection(&inventory) {
        if !actual.contains(xpass) {
            failures.push(format!("xpass {}", xpass.display()));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n"))
    }
}

fn semantic_gaps(cases: &[Case]) -> Result<BTreeSet<Gap>, String> {
    let mut gaps = BTreeSet::new();
    for case in cases {
        let run = run_case(case, Chunking::Whole)?;
        for mismatch in run.mismatches {
            gaps.insert(mismatch.gap);
        }
    }
    Ok(gaps)
}

fn operation_lengths(case: &Case) -> Vec<(usize, usize)> {
    let mut operation = 0usize;
    let mut lengths = Vec::new();
    for step in &case.steps {
        match step {
            Step::Write(bytes) => {
                lengths.push((operation, bytes.len()));
                operation += 1;
            }
            Step::Resize(_, _) | Step::Key(_, _) | Step::Pointer(..) => operation += 1,
            Step::Expect(_) => {}
        }
    }
    lengths
}

#[test]
fn native_corpus_is_structurally_valid_and_green() {
    let cases = corpus().unwrap();
    assert!(!cases.is_empty());
    assert!(cases.iter().all(|case| !case.source.is_empty()));
    assert!(cases.iter().all(|case| !case.tags.is_empty()));
    let xfails = parse_expectations(EXPECTATIONS).unwrap();
    grade(&cases, &xfails).unwrap();
}

fn report_fields(input: &str) -> Result<BTreeMap<&str, &str>, String> {
    let mut fields = BTreeMap::new();
    for (offset, line) in input.lines().enumerate().skip(1) {
        if line.is_empty() {
            break;
        }
        let number = offset.saturating_add(1);
        let Some((name, value)) = line.split_once(' ') else {
            return Err(format!("migration report:{number}: malformed field"));
        };
        if fields.insert(name, value).is_some() {
            return Err(format!("migration report:{number}: duplicate {name}"));
        }
    }
    Ok(fields)
}

fn numeric_report_field(fields: &BTreeMap<&str, &str>, name: &str) -> Result<usize, String> {
    fields
        .get(name)
        .ok_or_else(|| format!("migration report: missing {name}"))?
        .parse::<usize>()
        .map_err(|_| format!("migration report: invalid {name}"))
}

#[test]
fn libvterm_migration_is_attributed_and_self_consistent() {
    assert_eq!(
        migration_sha256::hex_digest(LIBVTERM_REPORT.as_bytes()),
        "3dfcb15a9d9070d5248b4ccd4f962fecf8e6a78025af5a8038325a21dd1bf098"
    );
    let fields = report_fields(LIBVTERM_REPORT).unwrap();
    assert_eq!(fields.get("release"), Some(&"libvterm-0.3.3"));
    assert_eq!(
        fields.get("tag-commit"),
        Some(&"9d6d2112335080312ef8c36667fa717ded4f7daf")
    );
    assert_eq!(
        fields.get("archive-url"),
        Some(&"https://github.com/neovim/libvterm/archive/refs/tags/v0.3.3.tar.gz")
    );
    assert_eq!(
        fields.get("archive-sha256"),
        Some(&"0babe3ab42c354925dadede90d352f054aa9c4ae6842ea803a20c9741e172e56")
    );
    assert_eq!(numeric_report_field(&fields, "source-files").unwrap(), 42);
    assert_eq!(numeric_report_field(&fields, "source-cases").unwrap(), 386);
    assert_eq!(
        numeric_report_field(&fields, "source-assertions-raw").unwrap(),
        1_230
    );
    assert_eq!(
        numeric_report_field(&fields, "source-assertions-expanded").unwrap(),
        1_248
    );
    let imported = corpus()
        .unwrap()
        .into_iter()
        .filter(|case| case.source.starts_with("libvterm-0.3.3:t/"))
        .collect::<Vec<_>>();
    assert_eq!(imported.len(), 121);
    assert_eq!(
        numeric_report_field(&fields, "native-cases").unwrap(),
        imported.len()
    );
    let excluded_cases = numeric_report_field(&fields, "excluded-cases").unwrap();
    assert_eq!(excluded_cases, 265);
    assert_eq!(imported.len().saturating_add(excluded_cases), 386);
    let converted = numeric_report_field(&fields, "converted-assertions").unwrap();
    let excluded = numeric_report_field(&fields, "excluded-assertions").unwrap();
    assert_eq!(converted, 422);
    assert_eq!(excluded, 826);
    assert_eq!(converted.saturating_add(excluded), 1_248);
    let native_sha256 =
        migration_sha256::hex_digest(include_str!("../spec/vt/libvterm-0.3.3.term").as_bytes());
    assert_eq!(
        fields.get("native-sha256").copied(),
        Some(native_sha256.as_str())
    );
    let manifest_sha256 = migration_sha256::hex_digest(LIBVTERM_SOURCE_MANIFEST.as_bytes());
    assert_eq!(
        fields.get("source-manifest-sha256").copied(),
        Some(manifest_sha256.as_str())
    );
    assert!(imported.iter().all(|case| case.id.starts_with("libvterm/")));
    assert_eq!(
        imported
            .iter()
            .flat_map(|case| &case.steps)
            .filter(|step| matches!(step, Step::Write(_)))
            .count(),
        1_068
    );
    for case in &imported {
        let mut awaiting_reply_check = false;
        for step in &case.steps {
            match step {
                Step::Write(_) => {
                    assert!(
                        !awaiting_reply_check,
                        "{} has a write without a reply checkpoint",
                        case.id
                    );
                    awaiting_reply_check = true;
                }
                Step::Expect(Expectation::Reply(_)) => awaiting_reply_check = false,
                Step::Resize(_, _) | Step::Key(_, _) | Step::Pointer(..) | Step::Expect(_) => {}
            }
        }
        assert!(
            !awaiting_reply_check,
            "{} ends without a reply checkpoint",
            case.id
        );
    }
}

#[test]
fn generated_expectations_exactly_match_imported_semantic_gaps() {
    let cases = corpus().unwrap();
    let gaps = semantic_gaps(&cases).unwrap();
    let expected = parse_expectations(EXPECTATIONS).unwrap();
    assert_eq!(gaps, expected);
    assert_eq!(gaps.len(), 0);
}

#[test]
#[ignore = "developer-facing expectations generator"]
fn print_semantic_expectations_overlay() {
    for gap in semantic_gaps(&corpus().unwrap()).unwrap() {
        println!("xfail {}", gap.display());
    }
}

#[test]
fn every_seed_case_is_independent_of_input_chunking() {
    for case in corpus().unwrap() {
        let expected = run_case(&case, Chunking::Whole).unwrap();
        assert_eq!(
            run_case(&case, Chunking::Bytes).unwrap(),
            expected,
            "{} changed when written bytewise",
            case.id
        );
        for round in 0..4 {
            assert_eq!(
                run_case(&case, Chunking::Random { round }).unwrap(),
                expected,
                "{} changed under deterministic random chunks in round {round}",
                case.id
            );
        }
        for (operation, length) in operation_lengths(&case) {
            for at in 0..=length {
                assert_eq!(
                    run_case(&case, Chunking::Split { operation, at }).unwrap(),
                    expected,
                    "{} changed when operation {operation} split at {at}",
                    case.id
                );
            }
        }
    }
}

#[test]
fn osc_refusal_preserves_complete_values_and_resynchronizes() {
    let mut t = Terminal::new(1, 8).unwrap();
    let none = Alloc::new(0);
    t.feed(b"\x1b]");
    t.string_byte(&none, StringKind::Osc, b'2');
    t.feed(b"2;discarded\x07A");
    assert_eq!(t.title(), None);
    assert_eq!(t.row_text(0).unwrap(), "A       ");
    t.feed(b"\x1b]2;kept\x07\x1b]52;c;YQ==\x07");
    for payload in [b"2;new".as_slice(), b"52;c;Yg=="] {
        t.osc.extend_from_slice(payload);
        t.dispatch_osc(&none);
    }
    assert_eq!(t.title(), Some("kept"));
    let malformed = b"a\xf0\x90\x80b\xff\xe0\x80\x80";
    t.osc_title(&Alloc::new(1), malformed);
    assert_eq!(t.title(), Some(String::from_utf8_lossy(malformed).as_ref()));
    let wide = "🦀".repeat(MAX_TITLE);
    t.osc_title(&Alloc::new(1), wide.as_bytes());
    assert_eq!(t.title(), Some(wide.as_str()));
    assert_eq!(t.take_clipboard_write().as_deref(), Some("a"));
    for attempts in 0..3 {
        t.osc_link(&Alloc::new(attempts), b"id=key;new");
        assert_eq!(t.attributes.link, 0);
        assert_eq!(t.next_link, 1);
        assert!(t.links.is_empty());
    }
    t.osc_link(&Alloc::new(3), b"id=key;old");
    t.osc_link(&none, b"id=key;new");
    assert_eq!(t.attributes.link, 0);
    assert_eq!(t.link(1), Some("old"));
    t.osc_link(&none, b"id=key;old");
    assert_eq!(t.attributes.link, 1);
}

#[test]
fn a_row_of_four_byte_scalars_takes_one_reservation() {
    let mut t = Terminal::new(1, 3).unwrap();
    let blank = t.row_text_in(&Alloc::new(1), 0).unwrap();
    assert!(blank.capacity() >= 4 * t.columns());
    t.feed("🦀🦀🦀".as_bytes());
    let none = Alloc::new(0);
    assert_eq!(t.row_text_in(&none, 1), Err(GridError::Row(1)));
    assert_eq!(t.row_text_in(&none, 0), Err(GridError::Storage));
    assert_eq!(t.row_text_in(&Alloc::new(1), 0).unwrap(), "🦀🦀🦀");
    assert_eq!(t.row_text(0).unwrap(), "🦀🦀🦀");
}

#[test]
fn grid_refusal_keeps_both_screens_and_history() {
    let none = Alloc::new(0);
    assert_eq!(Terminal::new_in(&none, 0, 1), Err(GridError::Empty));
    assert_eq!(
        Terminal::new_in(&none, MAX_DIMENSION, MAX_DIMENSION),
        Err(GridError::Limit(MAX_DIMENSION, MAX_DIMENSION))
    );
    // Five buffers per screen, plus the primary history index and arena.
    for attempts in 0..12 {
        assert_eq!(
            Terminal::new_in(&Alloc::new(attempts), 3, 6),
            Err(GridError::Storage)
        );
    }
    let fixture = || {
        let mut t = Terminal::new_in(&Alloc::new(12), 3, 6).unwrap();
        t.feed(b"older\r\nearlier text\r\nlive\x1b7\x1b[?1049hother\x1b7\x1b[?1049l");
        t
    };
    let mut t = fixture();
    let before = fixture();
    for attempts in 0..10 {
        assert_eq!(
            t.resize_in(&Alloc::new(attempts), 1, 4),
            Err(GridError::Storage)
        );
        assert_eq!(t, before);
    }
    t.resize_in(&Alloc::new(10), 1, 4).unwrap();
    assert_eq!(t.row_text(0).unwrap(), "live");
    assert_eq!(t.alternate.cell(0, 0).unwrap().scalar, 'o');
    assert_eq!(t.history_lines(), before.history_lines() + 2);
}

#[test]
fn malformed_streams_resynchronize_within_fixed_bounds() {
    assert!(Terminal::new(0, 1).is_err());
    assert!(Terminal::new(1, 0).is_err());
    assert!(Terminal::new(MAX_DIMENSION, MAX_DIMENSION).is_err());

    let mut terminal = Terminal::new(2, 8).unwrap();
    let mut too_many = b"\x1b[".to_vec();
    for _ in 0..=MAX_CSI_PARAMS {
        too_many.extend_from_slice(b"1;");
    }
    too_many.extend_from_slice(b"1mX");
    terminal.feed(&too_many);
    assert_eq!(terminal.row_text(0).unwrap(), "X       ");

    let mut ignored = b"\x1b]".to_vec();
    ignored.extend(std::iter::repeat_n(b'x', 8 * 1024));
    ignored.extend_from_slice(b"\x1b\\OK");
    terminal.feed(&ignored);
    assert_eq!(terminal.row_text(0).unwrap(), "XOK     ");

    for _ in 0..20_000 {
        terminal.feed(b"\x1b[6n");
    }
    assert!(terminal.replies().len() <= MAX_REPLY_BYTES);
}

fn take_replies(t: &mut Terminal) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    t.drain_replies(|reply| {
        out.push(reply.to_vec());
        Ok::<_, ()>(())
    })
    .unwrap();
    out
}

#[test]
fn draining_reuses_storage_even_when_the_consumer_stops() {
    let mut t = Terminal::new(1, 1).unwrap();
    t.append_reply(b"one");
    t.append_reply(b"two");
    let mut calls = 0;
    assert_eq!(
        t.drain_replies(|reply| {
            calls += 1;
            assert_eq!(reply, b"one");
            Err("closed")
        }),
        Err("closed")
    );
    assert_eq!(calls, 1);
    t.append_reply_in(&td_alloc::Alloc::new(0), b"new");
    assert_eq!(take_replies(&mut t), [b"new"]);
    assert!(!t.take_bell());
}

#[test]
fn search_finds_overlapping_prefixes_across_history_and_wraps() {
    let mut t = Terminal::new(2, 3).unwrap();
    t.feed("aBabaBaλaBa".as_bytes());
    // The two matches overlap, and the second crosses onto the live grid.
    let older = Found {
        start: (0, 0),
        end: (1, 1),
    };
    let newer = Found {
        start: (0, 2),
        end: (2, 0),
    };
    for (direction, first, next) in [(Toward::Newer, older, newer), (Toward::Older, newer, older)] {
        assert_eq!(t.search("ababa", None, direction), Some(first));
        assert_eq!(t.search("ababa", Some(first.start), direction), Some(next));
        assert_eq!(t.search("ababa", Some(next.start), direction), None);
        assert!(t.still_matches("ababa", next));
        assert_eq!(
            t.search("abaλaba", None, direction),
            Some(Found {
                start: (1, 1),
                end: (3, 1)
            })
        );
    }
    t.feed(b"\r\nabc");
    assert_eq!(t.search("a abc", None, Toward::Newer), None);
}

#[test]
fn the_reply_and_its_boundary_are_admitted_together() {
    for attempts in 0..2 {
        let mut t = Terminal::new(1, 1).unwrap();
        t.append_reply_in(&td_alloc::Alloc::new(attempts), b"refused");
        assert!(t.take_bell());
        assert!(t.replies().is_empty());
        assert!(t.reply_ends.is_empty());
        t.append_reply(b"first");
        let too_long = vec![0; t.replies.capacity()];
        t.append_reply_in(&td_alloc::Alloc::new(0), &too_long);
        assert!(t.take_bell());
        assert_eq!(take_replies(&mut t), [b"first"]);
    }
}

#[test]
fn cursor_reports_fit_the_widest_coordinates() {
    for (rows, columns) in [(1, MAX_DIMENSION), (MAX_DIMENSION, 1)] {
        let mut t = Terminal::new(rows, columns).unwrap();
        t.feed(format!("\x1b[{rows};{columns}H\x1b[6n").as_bytes());
        assert_eq!(t.replies(), format!("\x1b[{rows};{columns}R").as_bytes());
    }
}

#[test]
fn replies_are_bounded_drainable_and_reusable() {
    let mut terminal = Terminal::new(1, 1).unwrap();
    for _ in 0..20_000 {
        terminal.feed(b"\x1b[6n");
    }
    // The drained sequences ARE the buffer, split — nothing added, nothing
    // lost. Held to the flat accessor rather than to a shape, because the
    // boundaries are recorded beside the bytes and an index out of step with
    // them drops replies SILENTLY: a bad end makes the split skip that reply
    // and every one after it, which every other assertion here survives.
    let flat = terminal.replies().to_vec();
    let replies = take_replies(&mut terminal);
    assert!(!replies.is_empty());
    assert_eq!(replies.concat(), flat);
    // Each reply arrives on its own — td-term/DESIGN.md §2's atomicity unit — so the COUNT is
    // what the ceiling admitted, not one batch and not one short. The ceiling
    // charges each reply its bytes AND its boundary, so what fits is fewer
    // than the bytes alone would suggest.
    assert!(replies.iter().all(|reply| reply == b"\x1b[1;1R"));
    assert_eq!(
        replies.len(),
        MAX_REPLY_BYTES / (b"\x1b[1;1R".len() + std::mem::size_of::<usize>())
    );
    assert!(flat.len() <= MAX_REPLY_BYTES);
    assert!(terminal.take_bell());
    assert!(terminal.replies().is_empty());
    terminal.feed(b"\x1b[5n");
    assert_eq!(take_replies(&mut terminal), vec![b"\x1b[0n".to_vec()]);
    assert!(terminal.replies().is_empty());

    // ORDER, which needs two replies that differ: identical ones cannot tell
    // the queue apart from its reverse, and a program matching answers to the
    // questions it asked reads them positionally.
    terminal.feed(b"\x1b[c\x1b[5n");
    assert_eq!(
        take_replies(&mut terminal),
        vec![b"\x1b[?1;0c".to_vec(), b"\x1b[0n".to_vec()]
    );
}

#[test]
fn bell_is_coalesced_and_drainable() {
    let mut terminal = Terminal::new(1, 1).unwrap();
    terminal.feed(b"\x07\x07");
    assert!(terminal.take_bell());
    assert!(!terminal.take_bell());
    terminal.feed(b"\x07");
    assert!(terminal.take_bell());
}

fn assert_terminal_invariants(terminal: &Terminal) {
    for screen in [&terminal.primary, &terminal.alternate] {
        assert_eq!(
            screen.cells.len(),
            screen.rows.checked_mul(screen.columns).unwrap()
        );
        assert!(screen.cursor_row < screen.rows);
        assert!(screen.cursor_column < screen.columns);
        assert!(screen.scroll_top < screen.scroll_bottom);
        assert!(screen.scroll_bottom <= screen.rows);
        assert_eq!(screen.tabs.len(), screen.columns);
        assert_eq!(screen.wrapped_rows.len(), screen.rows);
        assert_eq!(screen.damaged_rows.len(), screen.rows);
        assert_eq!(
            screen.history.cells,
            screen
                .history
                .lines
                .iter()
                .map(|line| line.length)
                .sum::<usize>()
        );
        assert_eq!(
            screen.history.stored,
            screen
                .history
                .lines
                .iter()
                .map(|line| line.stored)
                .sum::<usize>()
        );
        assert!(screen
            .history
            .lines
            .iter()
            .all(|line| line.stored <= line.length));
        assert!(screen.history.stored <= screen.history.max_cells);
        assert_eq!(screen.extents.len(), screen.rows);
        for row in 0..screen.rows {
            let extent = screen.extent(row);
            assert!(extent <= screen.columns);
            assert!(
                screen.row(row).unwrap()[extent..]
                    .iter()
                    .all(|cell| *cell == DEFAULT_BLANK),
                "row {row} holds text past its extent {extent}"
            );
        }
        assert!(screen.history.max_cells <= MAX_HISTORY_CELLS);
        assert!(screen.history.cells <= MAX_HISTORY_TEXT);
        assert!(
            screen.history.storage_bytes()
                <= MAX_HISTORY_BYTES.saturating_sub(HISTORY_ALLOCATOR_MARGIN)
        );
        assert!(screen
            .history
            .lines
            .iter()
            .all(|line| line.start < screen.history.max_cells));
    }
    assert!(terminal.replies().len() <= MAX_REPLY_BYTES);
}

/// The push counter exists to differ from the retained-line count, and the
/// two agree until history evicts -- so without driving a terminal past its
/// ceiling, `history_pushed` could return `history_lines` and nothing would
/// notice. This is what makes the counter's existence observable.
#[test]
fn the_push_counter_outruns_the_lines_history_still_holds() {
    let width = 4_096;
    let mut terminal = Terminal::new(1, width).unwrap();
    let row = vec![b'x'; width];
    for _ in 0..400 {
        terminal.feed(&row);
    }
    let pushed = terminal.history_pushed();
    let lines = terminal.history_lines();
    assert!(lines > 0);
    assert!(
        pushed > u64::try_from(lines).unwrap(),
        "{pushed} pushed, {lines} retained: nothing was evicted"
    );

    // An anchor from before the flood names an evicted line, so the view
    // rides the top of what remains rather than following the live bottom.
    let mut viewport = keys::Viewport::new();
    viewport.apply(
        &keys::Action::Scroll(keys::Scroll::Back),
        terminal.rows(),
        keys::Scrollback {
            epoch: terminal.history_epoch(),
            pushed: 1,
            lines: 1,
        },
    );
    assert_eq!(viewport.offset(scrollback(&terminal)), lines);
    terminal.feed(&row);
    assert_eq!(
        viewport.offset(scrollback(&terminal)),
        terminal.history_lines()
    );
}

#[test]
fn history_evicts_whole_non_reflowing_lines_within_its_byte_ceiling() {
    let width = 4_096;
    let mut terminal = Terminal::new(1, width).unwrap();
    let row = vec![b'x'; width];
    for _ in 0..400 {
        terminal.feed(&row);
    }
    let history = &terminal.primary.history;
    assert!(history.storage_bytes() <= MAX_HISTORY_BYTES.saturating_sub(HISTORY_ALLOCATOR_MARGIN));
    assert!(history.cells <= MAX_HISTORY_CELLS);
    assert_eq!(history.cells % width, 0);
    assert!(history
        .lines
        .iter()
        .all(|line| line.length == width && line.wrapped));
    terminal.resize(1, 64).unwrap();
    assert!(terminal
        .primary
        .history
        .lines
        .iter()
        .all(|line| line.length == width));
}

#[test]
fn history_lines_remain_readable_across_the_ring_boundary() {
    let mut history = History::new_in(&Alloc::new(2), true).unwrap();
    history.arena = Vec::with_capacity(5);
    history.max_cells = 5;
    history.max_lines = 4;
    let first = [
        Cell {
            scalar: 'a',
            attributes: Attributes::default(),
        },
        Cell {
            scalar: 'b',
            attributes: Attributes::default(),
        },
        Cell {
            scalar: 'c',
            attributes: Attributes::default(),
        },
    ];
    history.push_line(&first, 0, (first.len(), first.len()), false);
    let second = [
        Cell {
            scalar: 'd',
            attributes: Attributes::default(),
        },
        Cell {
            scalar: 'e',
            attributes: Attributes::default(),
        },
        Cell {
            scalar: 'f',
            attributes: Attributes::default(),
        },
        Cell {
            scalar: 'g',
            attributes: Attributes::default(),
        },
    ];
    history.push_line(&second, 0, (second.len(), second.len()), true);
    assert_eq!(history.lines.len(), 1);
    assert_eq!(history.line_cell(0, 0).map(|cell| cell.scalar), Some('d'));
    assert_eq!(history.line_cell(0, 1).map(|cell| cell.scalar), Some('e'));
    assert_eq!(history.line_cell(0, 2).map(|cell| cell.scalar), Some('f'));
    assert_eq!(history.line_cell(0, 3).map(|cell| cell.scalar), Some('g'));
    assert_eq!(history.line_cell(0, 4), None);
}

#[test]
fn deterministic_arbitrary_bytes_are_total_bounded_and_chunk_invariant() {
    for case in 0..64u64 {
        let mut seed = case.saturating_add(1);
        let mut bytes = Vec::with_capacity(1_024);
        for _ in 0..1_024 {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            bytes.push((seed >> 32) as u8);
        }

        let mut whole = Terminal::new(7, 19).unwrap();
        whole.screen_mut().damaged_rows.fill(false);
        whole.feed(&bytes);
        assert_terminal_invariants(&whole);

        let mut bytewise = Terminal::new(7, 19).unwrap();
        bytewise.screen_mut().damaged_rows.fill(false);
        for byte in &bytes {
            bytewise.feed(std::slice::from_ref(byte));
        }
        assert_eq!(bytewise, whole, "arbitrary stream {case} changed bytewise");

        let mut random = Terminal::new(7, 19).unwrap();
        random.screen_mut().damaged_rows.fill(false);
        let mut chunk_seed = case ^ 0x5eed_5eed;
        feed_random(&mut random, &bytes, &mut chunk_seed);
        assert_eq!(random, whole, "arbitrary stream {case} changed by chunks");
    }
}

#[test]
fn corpus_parser_rejects_silent_coverage_loss() {
    let unknown = "case parser/unknown\nsource td\ntags core\nsize 1 1\nwat b\"x\"\nend\n";
    assert!(parse_file("bad.term", unknown)
        .unwrap_err()
        .contains("unknown statement"));

    let unknown_tag = "case parser/tag\nsource td\ntags surprise\nsize 1 1\nwrite b\"x\"\nexpect row 0 \"x\"\nend\n";
    assert!(parse_file("bad.term", unknown_tag)
        .unwrap_err()
        .contains("unknown feature tag"));

    let bad_escape = "case parser/escape\nsource td\ntags core\nsize 1 1\nwrite b\"\\q\"\nexpect row 0 \"x\"\nend\n";
    assert!(parse_file("bad.term", bad_escape)
        .unwrap_err()
        .contains("unsupported escape"));

    let missing_tags =
        "case parser/tags\nsource td\nsize 1 1\nwrite b\"x\"\nexpect row 0 \"x\"\nend\n";
    assert!(parse_file("bad.term", missing_tags)
        .unwrap_err()
        .contains("has no feature tags"));

    let escaped_grid = "case parser/grid\nsource td\ntags core\nsize 1 2\nwrite b\"x\"\nexpect cell 1 0 \"x\" fg=default bg=default attrs=none\nend\n";
    assert!(parse_file("bad.term", escaped_grid)
        .unwrap_err()
        .contains("escapes 1x2"));

    let short_row =
        "case parser/row\nsource td\ntags core\nsize 1 2\nwrite b\"x\"\nexpect row 0 \"x\"\nend\n";
    assert!(parse_file("bad.term", short_row)
        .unwrap_err()
        .contains("has 1 cells for a 2-column grid"));

    let long_glyph =
        "case parser/glyph\nsource td\ntags core\nsize 1 2\nwrite b\"x\"\nexpect glyph 0 0 \"xy\"\nend\n";
    assert!(parse_file("bad.term", long_glyph)
        .unwrap_err()
        .contains("requires exactly one scalar"));

    let short_text =
        "case parser/text\nsource td\ntags core\nsize 1 2\nwrite b\"x\"\nexpect text 0 \"x\"\nend\n";
    assert!(parse_file("bad.term", short_text)
        .unwrap_err()
        .contains("has 1 cells for a 2-column grid"));

    // An empty title is spelled `none`, and a bare word is neither.
    let empty_title =
        "case parser/title\nsource td\ntags core\nsize 1 1\nwrite b\"x\"\nexpect title \"\"\nend\n";
    assert!(parse_file("bad.term", empty_title)
        .unwrap_err()
        .contains("an empty title is `title none`"));
    let bare_title =
        "case parser/title\nsource td\ntags core\nsize 1 1\nwrite b\"x\"\nexpect title x\nend\n";
    assert!(parse_file("bad.term", bare_title).is_err());

    // The key vocabulary is the adapter's own table; an unknown key or a
    // second key in one chord is a corpus error, not a silent no-op.
    let unknown_key =
        "case parser/key\nsource td\ntags core input\nsize 1 1\nkey ctrl+f13\nexpect input b\"a\"\nend\n";
    assert!(parse_file("bad.term", unknown_key)
        .unwrap_err()
        .contains("unknown key"));

    let two_keys =
        "case parser/keys\nsource td\ntags core input\nsize 1 1\nkey a+b\nexpect input b\"a\"\nend\n";
    assert!(parse_file("bad.term", two_keys)
        .unwrap_err()
        .contains("names two keys"));

    let early_key =
        "case parser/early\nsource td\ntags core input\nkey a\nsize 1 1\nexpect input b\"a\"\nend\n";
    assert!(parse_file("bad.term", early_key)
        .unwrap_err()
        .contains("key precedes size"));

    let bad_input =
        "case parser/input\nsource td\ntags core input\nsize 1 1\nkey a\nexpect input \"a\"\nend\n";
    assert!(parse_file("bad.term", bad_input)
        .unwrap_err()
        .contains("byte literal"));

    // A case whose only operation is a key is still a case.
    let keys_only =
        "case parser/only\nsource td\ntags core input\nsize 1 1\nkey a\nexpect input b\"a\"\nend\n";
    let parsed = parse_file("good.term", keys_only).unwrap();
    assert_eq!(parsed.len(), 1);
    assert!(matches!(parsed[0].steps.first(), Some(Step::Key(30, 0))));
}

/// A title expectation fails on any other title, so `parser/osc-title`,
/// which the terminfo status line names, is not a claim that passes
/// whatever the model does.
#[test]
fn a_title_expectation_fails_on_another_title() {
    for (write, wrong) in [
        ("\\e]2;t\\x07", "expect title \"other\""),
        ("\\e]2;t\\x07", "expect title none"),
        ("x", "expect title \"t\""),
    ] {
        let case = format!(
            "case parser/title\nsource td\ntags core\nsize 1 1\nwrite b\"{write}\"\n{wrong}\nend\n"
        );
        let cases = parse_file("title.term", &case).unwrap();
        let run = run_case(&cases[0], Chunking::Whole).unwrap();
        assert_eq!(run.mismatches.len(), 1, "{wrong}");
    }
}

#[test]
fn corpus_inventory_covers_every_native_case_file() {
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("spec/vt");
    let mut actual = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("term"))
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    actual.sort();
    let mut embedded = CORPUS
        .iter()
        .map(|(name, _)| (*name).to_string())
        .collect::<Vec<_>>();
    embedded.sort();
    assert_eq!(
        embedded, actual,
        "every native .term file must be embedded in CORPUS"
    );
}

#[test]
fn expectations_overlay_rejects_xpass_and_stale_entries() {
    let cases = parse_file(
        "one.term",
        "case parser/one\nsource td\ntags core\nsize 1 1\nwrite b\"x\"\nexpect row 0 \"x\"\nend\n",
    )
    .unwrap();
    let xpass = parse_expectations("xfail parser/one expectation 1\n").unwrap();
    assert_eq!(
        grade(&cases, &xpass).unwrap_err(),
        "xpass parser/one expectation 1"
    );
    let stale = parse_expectations("xfail parser/missing expectation 1\n").unwrap();
    assert_eq!(
        grade(&cases, &stale).unwrap_err(),
        "stale xfail parser/missing expectation 1"
    );

    let mismatch = parse_file(
        "mismatch.term",
        "case parser/mismatch\nsource td\ntags core\nsize 1 1\nwrite b\"x\"\nexpect row 0 \"y\"\nexpect cursor 0 0\nend\n",
    )
    .unwrap();
    let incomplete = parse_expectations("xfail parser/mismatch expectation 1\n").unwrap();
    assert!(grade(&mismatch, &incomplete)
        .unwrap_err()
        .contains("unexpected failure parser/mismatch expectation 2"));
    let expected = parse_expectations(
        "xfail parser/mismatch expectation 1\nxfail parser/mismatch expectation 2\n",
    )
    .unwrap();
    grade(&mismatch, &expected).unwrap();
    assert_eq!(
        run_case(&mismatch[0], Chunking::Whole).unwrap(),
        run_case(&mismatch[0], Chunking::Bytes).unwrap()
    );
}

/// td-term/DESIGN.md §2 requires every capability in the shipped terminfo entry to name a
/// blocking native case. The corpus lives here, so the check does too.
#[test]
fn every_terminfo_capability_names_a_case_that_passes() {
    let entry = crate::vt_terminfo::parse().unwrap();
    let cases = corpus().unwrap();
    let ids: BTreeSet<&str> = cases.iter().map(|case| case.id.as_str()).collect();
    let xfails = parse_expectations(EXPECTATIONS).unwrap();
    for capability in &entry.capabilities {
        assert!(
            ids.contains(capability.case),
            "{} names {:?}, which is not a corpus case",
            capability.name,
            capability.case
        );
        assert!(
            !xfails.iter().any(|gap| gap.case == capability.case),
            "{} names {:?}, which is a known failure rather than a blocking case",
            capability.name,
            capability.case
        );
    }
}

/// Naming a case only pins the attribution if the case actually carries the
/// operation. Key capabilities and replies are checked byte-for-byte, because
/// those are emitted exactly as the entry spells them. Output capabilities are
/// checked by escape sequence: same introducer, private flag and final byte,
/// and — for the finals where a PARAMETER SELECTS THE OPERATION rather than
/// counting or positioning — the same parameters too. `\e[J` and `\e[2J` are
/// different erases and must not prove each other, while `\e[A` and `\e[3A`
/// are the same motion by different distances and must. Parameterized
/// capabilities are not skipped: their `%` expressions are stripped to the
/// literal skeleton first, and a capability that branches (`%?`, such as
/// `setaf`) must have every literal run of three or more bytes present, which
/// is what ties `setaf`/`setab` to a case using the `38;5`/`48;5` form.
#[test]
fn literal_terminfo_capabilities_appear_in_the_case_they_name() {
    const KEYS: &[&str] = &[
        "kbs", "kcbt", "kcuu1", "kcud1", "kcuf1", "kcub1", "khome", "kend", "kpp", "knp", "kich1",
        "kdch1", "kf1", "kf2", "kf3", "kf4", "kf5", "kf6", "kf7", "kf8", "kf9", "kf10", "kf11",
        "kf12", "kmous", "kLFT", "kRIT", "kHOM", "kEND",
    ];
    const REPLIES: &[&str] = &["u6", "u8"];
    /// Finals whose parameter names the operation. `m` is here too, but as a
    /// subset rather than an equality: an SGR case legitimately sets several
    /// attributes at once.
    // `c` is here because a device-attributes reply IS its parameters.
    const SELECTS: &[u8] = b"JKghlmc";

    /// The literal bytes a capability always emits, with terminfo's `%`
    /// expressions removed.
    fn skeleton(bytes: &[u8]) -> Vec<u8> {
        let mut output = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while let Some(byte) = bytes.get(index) {
            if *byte != b'%' {
                output.push(*byte);
                index += 1;
                continue;
            }
            match bytes.get(index + 1) {
                // `%{n}` and `%'c'` carry a delimited literal operand.
                Some(b'{') => {
                    index += 2;
                    while matches!(bytes.get(index), Some(byte) if *byte != b'}') {
                        index += 1;
                    }
                    index += 1;
                }
                Some(b'\'') => {
                    index += 2;
                    while matches!(bytes.get(index), Some(byte) if *byte != b'\'') {
                        index += 1;
                    }
                    index += 1;
                }
                // `%%` is a literal percent; anything else is a one-byte op.
                Some(b'%') => {
                    output.push(b'%');
                    index += 2;
                }
                // A branch operator separates literal runs that belong to
                // DIFFERENT branches; without a break `setaf`'s `3` and `9`
                // and `38;5;` would merge into one run no case can contain.
                // `%pN`, `%PX` and `%gX` take a one-byte operand; without
                // this the operand survives as a literal digit and joins the
                // run beside it.
                Some(b'p' | b'P' | b'g') => index += 3,
                Some(b'?' | b't' | b'e' | b';') => {
                    output.push(b' ');
                    index += 2;
                }
                Some(_) => index += 2,
                None => index += 1,
            }
        }
        output
    }

    /// Every CSI in a byte stream, as (private, parameters, final byte). An
    /// omitted parameter list reads as the default the finals below use.
    fn csis(bytes: &[u8]) -> Vec<(bool, Vec<u16>, u8)> {
        let mut found = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            if bytes.get(index) != Some(&0x1b) || bytes.get(index + 1) != Some(&b'[') {
                index += 1;
                continue;
            }
            let mut at = index + 2;
            let private = bytes.get(at) == Some(&b'?');
            if private {
                at += 1;
            }
            let start = at;
            while matches!(bytes.get(at), Some(byte) if byte.is_ascii_digit() || *byte == b';') {
                at += 1;
            }
            let text = bytes.get(start..at).unwrap_or_default();
            let mut parameters: Vec<u16> = text
                .split(|byte| *byte == b';')
                .filter_map(|field| std::str::from_utf8(field).ok()?.parse::<u16>().ok())
                .collect();
            match bytes.get(at) {
                Some(final_byte) if (0x40..=0x7e).contains(final_byte) => {
                    if parameters.is_empty() && SELECTS.contains(final_byte) {
                        parameters.push(0);
                    }
                    found.push((private, parameters, *final_byte));
                    index = at + 1;
                }
                _ => index += 1,
            }
        }
        found
    }

    let entry = crate::vt_terminfo::parse().unwrap();
    let cases = corpus().unwrap();
    let mut checked = 0;
    let mut missing = Vec::new();
    for capability in &entry.capabilities {
        let crate::vt_terminfo::Value::Bytes(bytes) = &capability.value else {
            continue;
        };
        // `acsc` is a translation table, not a stream any case carries.
        if capability.name == "acsc" {
            continue;
        }
        let case = cases
            .iter()
            .position(|case| case.id == capability.case)
            .and_then(|index| cases.get(index))
            .unwrap_or_else(|| panic!("{} names no case", capability.name));
        let is_key = KEYS.contains(&capability.name);
        let is_reply = REPLIES.contains(&capability.name);
        let mut streams: Vec<&[u8]> = Vec::new();
        for step in &case.steps {
            match step {
                Step::Write(written) if !is_key && !is_reply => streams.push(written),
                Step::Expect(Expectation::Input(input)) if is_key => streams.push(input),
                Step::Expect(Expectation::Reply(reply)) if is_reply => streams.push(reply),
                _ => {}
            }
        }
        let body = skeleton(bytes);
        let contains = |needle: &[u8]| {
            !needle.is_empty()
                && streams
                    .iter()
                    .any(|stream| stream.windows(needle.len()).any(|window| window == needle))
        };
        let found = if is_key {
            // A key is emitted exactly as the entry spells it, so nothing is
            // relaxed: matching `\e[15~` by shape would accept `\e[2~`.
            contains(bytes)
        } else if bytes.windows(2).any(|pair| pair == b"%?") {
            let runs = literal_runs(&body);
            !runs.is_empty() && runs.iter().all(|run| contains(run))
        } else {
            let wanted = csis(&body);
            if wanted.is_empty() {
                contains(&body)
            } else {
                wanted.iter().all(|(private, parameters, final_byte)| {
                    streams.iter().any(|stream| {
                        csis(stream).iter().any(|(had_private, had, had_final)| {
                            had_private == private
                                && had_final == final_byte
                                && match *final_byte {
                                    b'm' => parameters.iter().all(|want| had.contains(want)),
                                    byte if SELECTS.contains(&byte) => had == parameters,
                                    // A count or a coordinate: same operation.
                                    _ => true,
                                }
                        })
                    })
                })
            }
        };
        if !found {
            missing.push(format!(
                "{} = {:?} does not appear in {}",
                capability.name, bytes, capability.case
            ));
        }
        checked += 1;
    }
    assert!(missing.is_empty(), "{}", missing.join("\n"));
    // A classifier that silently matched nothing would pass every assertion.
    assert!(checked >= 90, "only {checked} capabilities checked");
}

/// Literal runs of three or more bytes, the parts of a branching capability
/// that are emitted whichever branch is taken often enough to identify it.
fn literal_runs(body: &[u8]) -> Vec<Vec<u8>> {
    let mut runs = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    for byte in body {
        if byte.is_ascii_digit() || *byte == b';' {
            current.push(*byte);
        } else {
            if current.len() >= 3 {
                runs.push(current.clone());
            }
            current.clear();
        }
    }
    if current.len() >= 3 {
        runs.push(current);
    }
    runs
}

/// OSC 8: the cells written after a link are its, until an empty URI,
/// an invalid one or an erase ends it, whichever terminator closed the
/// OSC; SGR leaves it be; a shared `id=` joins two runs into one link;
/// CAN cancels; a payload past the bound is dropped whole; the oldest
/// link is forgotten past the table's bound, and a reset forgets all.
#[test]
fn osc8_links_name_the_cells_written_in_them() {
    let link = |terminal: &Terminal, row: usize, column: usize| {
        terminal.cell(row, column).map(|cell| cell.attributes.link)
    };
    let mut terminal = Terminal::new(4, 16).unwrap();
    terminal.feed(b"\x1b]8;;https://e.example/a\x07A\x1b[1;31mB\x1b[0mC\x1b]8;;\x07D");
    let a = link(&terminal, 0, 0).unwrap();
    assert_ne!(a, 0);
    assert_eq!(terminal.link(a), Some("https://e.example/a"));
    assert_eq!(link(&terminal, 0, 1), Some(a), "SGR leaves it");
    assert_eq!(link(&terminal, 0, 2), Some(a), "SGR 0 too");
    assert_eq!(link(&terminal, 0, 3), Some(0), "an empty URI ends it");
    terminal.feed(b"\x1b]8;;https://e.example/b\x1b\\E\x1b]8;;\x1b\\F");
    let b = link(&terminal, 0, 4).unwrap();
    assert!(b > a, "ST ends an OSC as BEL does");
    assert_eq!(link(&terminal, 0, 5), Some(0));
    // A shared id joins runs; without one each run is its own link.
    terminal.feed(b"\x1b]8;id=x;https://e.example/c\x07G\x1b]8;;\x07H");
    terminal.feed(b"\x1b]8;id=x;https://e.example/c\x07I\x1b]8;;\x07");
    terminal.feed(b"\x1b]8;;https://e.example/c\x07J\x1b]8;;\x07");
    let g = link(&terminal, 0, 6).unwrap();
    assert_eq!(link(&terminal, 0, 8), Some(g));
    assert_ne!(link(&terminal, 0, 9), Some(g));
    // An invalid URI ends the open link rather than naming one.
    terminal.feed(b"\r\n\x1b]8;;https://e.example/d\x07K\x1b]8;;https://e.example/ x\x07L");
    assert_ne!(link(&terminal, 1, 0), Some(0));
    assert_eq!(link(&terminal, 1, 1), Some(0), "a space");
    let long = format!("\x1b]8;;https://e.example/{}\x07M", "y".repeat(MAX_URI));
    terminal.feed(long.as_bytes());
    assert_eq!(link(&terminal, 1, 2), Some(0), "past MAX_URI");
    // CAN cancels the OSC; one past MAX_OSC is dropped whole.
    terminal.feed(b"\x1b]8;;https://e.example/e\x18N");
    assert_eq!(link(&terminal, 1, 3), Some(0));
    terminal.feed(b"\x1b]8;;https://e.example/f\x07O");
    let o = link(&terminal, 1, 4).unwrap();
    let over = format!("\x1b]8;;https://e.example/{}\x07P", "z".repeat(MAX_OSC));
    terminal.feed(over.as_bytes());
    assert_eq!(
        link(&terminal, 1, 5),
        Some(o),
        "the overlong OSC changed nothing"
    );
    // An erase drops the link with the cell.
    terminal.feed(b"\x1b]8;;\x07\r\x1b[2K");
    assert_eq!(link(&terminal, 1, 4), Some(0));
    // ESC ends an OSC though no ST follows, and the escape still runs.
    terminal.feed(b"\x1b]8;;https://e.example/h\x1b[1mS");
    let s = link(&terminal, 1, 0).unwrap();
    assert_ne!(s, 0);
    assert!(terminal.cell(1, 0).unwrap().attributes.bold);
    // A C0 byte or UTF-8 in the URI ends the link; a DCS leaves it.
    terminal.feed(b"\x1b]8;;https://e.example/h\x07T\x1b]8;;https://e.\x01x/\x07U");
    assert_eq!(link(&terminal, 1, 2), Some(0), "a C0 byte");
    terminal.feed(b"\x1b]8;;https://e.example/h\x07V\x1b]8;;https://\xc3\xa9.example/\x07W");
    assert_eq!(link(&terminal, 1, 4), Some(0), "UTF-8");
    terminal.feed(b"\x1b]8;;https://e.example/h\x07X\x1bP8;;\x1b\\Y\x1b]8;;\x07\x1b[0m");
    assert_eq!(link(&terminal, 1, 6), link(&terminal, 1, 5), "a DCS");
    // DECRC restores the cursor, not the link: one opened since stays
    // open, and one ended since stays ended.
    terminal.feed(b"\x1b7\x1b]8;;https://e.example/i\x07\x1b8Z");
    let z = link(&terminal, 1, 7).unwrap();
    assert_eq!(terminal.link(z), Some("https://e.example/i"));
    terminal.feed(b"\x1b7\x1b]8;;\x07\x1b8\x1b[2;10H!");
    assert_eq!(link(&terminal, 1, 9), Some(0));
    // An id past MAX_LINK_ID joins nothing.
    let key = "k".repeat(MAX_LINK_ID + 1);
    for _ in 0..2 {
        terminal.feed(format!("\x1b]8;id={key};https://e.example/j\x07!\x1b]8;;\x07").as_bytes());
    }
    assert_ne!(link(&terminal, 1, 10), link(&terminal, 1, 11));
    assert_eq!(terminal.osc.len(), 0, "the payload's buffer is kept empty");
    // The table keeps the newest MAX_LINKS.
    for n in 0..MAX_LINKS {
        terminal.feed(format!("\x1b]8;;https://e.example/{n}\x07Q").as_bytes());
    }
    assert_eq!(terminal.link(a), None, "forgotten");
    assert_eq!(terminal.links.len(), MAX_LINKS);
    let newest = terminal.next_link - 1;
    assert_eq!(
        terminal.link(newest),
        Some(format!("https://e.example/{}", MAX_LINKS - 1).as_str())
    );
    terminal.feed(b"\x1bc");
    assert_eq!(terminal.link(newest), None, "a reset forgets");
    // Ids are never reused: past the last, no more links.
    terminal.next_link = u32::MAX;
    terminal.feed(b"\x1b]8;;https://e.example/g\x07R");
    assert_eq!(link(&terminal, 0, 0), Some(0));
}

/// OSC 133;A, with or without parameters, marks the next cell written,
/// and that one only, as a prompt's start; other OSC 133 marks, an erase
/// and a reset leave none. `prompt` finds the nearest marked row either
/// way from a line, in history and on the screen, and none on the
/// alternate screen.
#[test]
fn osc133_marks_prompts_and_prompt_finds_them() {
    let prompt = |terminal: &Terminal, row: usize, column: usize| {
        terminal
            .cell(row, column)
            .map(|cell| cell.attributes.prompt)
    };
    let mut terminal = Terminal::new(3, 10).unwrap();
    terminal.feed(b"\x1b]133;A\x07$ ls\r\n\x1b]133;A;cl=m\x1b\\% \x1b]133;B\x07x");
    assert_eq!(prompt(&terminal, 0, 0), Some(true));
    assert_eq!(prompt(&terminal, 0, 1), Some(false), "the first cell only");
    assert_eq!(prompt(&terminal, 1, 0), Some(true), "with parameters");
    assert_eq!(prompt(&terminal, 1, 2), Some(false), "133;B marks none");
    terminal.feed(b"\r\n\x1b]133;AB\x07y");
    assert_eq!(prompt(&terminal, 2, 0), Some(false), "133;AB is not A");
    terminal.feed(b"\x1b]133;A\x07\x1bcz");
    assert_eq!(
        prompt(&terminal, 0, 0),
        Some(false),
        "a reset drops one pending"
    );
    // A line editor's redraw writes over the prompt without a new mark:
    // the mark stays until an erase.
    terminal.feed(b"\x1b[2;1H\x1b]133;A\x07$ ls\r$ ls");
    assert_eq!(prompt(&terminal, 1, 0), Some(true), "redrawn");
    terminal.feed(b"\r\x1b[K");
    assert_eq!(prompt(&terminal, 1, 0), Some(false), "an erase drops it");
    // A screen switch drops one pending, either way.
    terminal.feed(b"\x1b]133;A\x07\x1b[?1049h\x1b[Hq");
    assert_eq!(prompt(&terminal, 0, 0), Some(false), "switched to");
    terminal.feed(b"\x1b]133;A\x07\x1b[?1049l\x1b[3;1Hr");
    assert_eq!(prompt(&terminal, 2, 0), Some(false), "switched back");
    // Lines 0 to 6, prompts on 0, 3 and 6; the screen holds 4 to 6.
    let mut terminal = Terminal::new(3, 10).unwrap();
    terminal.feed(b"\x1b]133;A\x07p0\r\na\r\nb\r\n\x1b]133;A\x07p1\r\nc\r\nd\r\n\x1b]133;A\x07p2");
    assert_eq!(terminal.scrollback().pushed, 4);
    assert_eq!(terminal.prompt(4, Toward::Older), Some(3));
    assert_eq!(terminal.prompt(3, Toward::Older), Some(0));
    assert_eq!(terminal.prompt(0, Toward::Older), None);
    assert_eq!(terminal.prompt(0, Toward::Newer), Some(3));
    assert_eq!(terminal.prompt(3, Toward::Newer), Some(6));
    assert_eq!(terminal.prompt(6, Toward::Newer), None);
    assert_eq!(terminal.prompt(9, Toward::Older), Some(6), "past the end");
    // A line older than history's first, once eviction has moved it:
    // nothing is older, and the newest prompt is newer.
    let mut evicted = Terminal::new(2, 4).unwrap();
    evicted.feed(b"\x1b]133;A\x07p\r\n");
    evicted.feed(&b"x\r\n".repeat(MAX_HISTORY_LINES + 8));
    evicted.feed(b"\x1b]133;A\x07q");
    let first = evicted.scrollback().pushed - evicted.scrollback().lines as u64;
    assert!(first > 0);
    assert_eq!(evicted.prompt(0, Toward::Older), None);
    assert_eq!(
        evicted.prompt(0, Toward::Newer),
        Some(evicted.scrollback().pushed + 1)
    );
    terminal.feed(b"\x1b[?1049h\x1b]133;A\x07q");
    assert_eq!(
        terminal.prompt(9, Toward::Older),
        None,
        "the alternate screen"
    );
}

/// OSC 0 and OSC 2 set the window title, ended by BEL or ST; OSC 1, the
/// icon's name, does not, nor does a zero-padded number. The title is
/// cut to MAX_TITLE characters, a character a title would not show is a
/// space, malformed UTF-8 is U+FFFD, and empty text clears it. Nothing
/// is printed, and a reset keeps it, as xterm's does.
#[test]
fn osc0_and_osc2_set_the_title() {
    let mut terminal = Terminal::new(1, 8).unwrap();
    assert_eq!(terminal.title(), None);
    terminal.feed(b"A\x1b]0;user@host: ~\x07B");
    assert_eq!(terminal.title(), Some("user@host: ~"));
    assert_eq!(terminal.row_text(0).unwrap(), "AB      ", "nothing printed");
    terminal.feed(b"\x1b]2;vim notes.txt\x1b\\");
    assert_eq!(terminal.title(), Some("vim notes.txt"), "ST ends it too");
    terminal.feed(b"\x1b]1;icon\x07\x1b]20;x\x07\x1b]2\x07\x1b]02;x\x07\x1b]00;x\x07");
    assert_eq!(terminal.title(), Some("vim notes.txt"), "not titles");
    terminal.feed(b"\x1b]2;a\tb\x01c\xe2\x80\xaed\xc2\x85e\0f\x07");
    assert_eq!(terminal.title(), Some("a b c d e f"), "unshowable, spaces");
    terminal.feed(b"\x1b]2;\x01\x07");
    assert_eq!(terminal.title(), Some(" "), "only spaces is a title");
    terminal.feed(b"\x1b]0;caf\xc3\xa9 \xff\x07");
    assert_eq!(terminal.title(), Some("caf\u{e9} \u{fffd}"));
    let long = format!("\x1b]2;{}\x07", "\u{e9}".repeat(MAX_TITLE + 1));
    terminal.feed(long.as_bytes());
    assert_eq!(
        terminal.title().map(|title| title.chars().count()),
        Some(MAX_TITLE)
    );
    // CAN cancels, and one past MAX_OSC is dropped whole.
    terminal.feed(b"\x1b]2;shell\x07\x1b]2;cancelled\x18");
    assert_eq!(terminal.title(), Some("shell"));
    let over = format!("\x1b]2;{}\x07", "z".repeat(MAX_OSC));
    terminal.feed(over.as_bytes());
    assert_eq!(terminal.title(), Some("shell"), "the overlong OSC");
    terminal.feed(b"\x1bc");
    assert_eq!(terminal.title(), Some("shell"), "a reset keeps it");
    terminal.feed(b"\x1b]0;\x07");
    assert_eq!(terminal.title(), None, "empty clears it");
}

/// The screen is a ring of rows that a whole-screen scroll turns. Turned
/// twice by output, its rows stay in order through scrolls down and up,
/// a reverse index at the top, and a region's scrolls, which copy rows.
#[test]
fn a_turned_ring_keeps_its_rows_in_order() {
    let mut terminal = Terminal::new(4, 3).unwrap();
    let rows = |terminal: &Terminal| -> Vec<String> {
        (0..4).map(|row| terminal.row_text(row).unwrap()).collect()
    };
    terminal.feed(b"a\r\nb\r\nc\r\nd\r\ne\r\nf");
    assert_eq!(rows(&terminal), ["c  ", "d  ", "e  ", "f  "]);
    terminal.feed(b"\x1b[2T");
    assert_eq!(rows(&terminal), ["   ", "   ", "c  ", "d  "], "SD 2");
    terminal.feed(b"\x1b[H\x1bM");
    assert_eq!(
        rows(&terminal),
        ["   ", "   ", "   ", "c  "],
        "RI at the top"
    );
    terminal.feed(b"\x1b[3S");
    assert_eq!(rows(&terminal), ["c  ", "   ", "   ", "   "], "SU 3");
    terminal.feed(b"\x1b[2;3r\x1b[2;1Hx\x1b[3;1Hy\x1b[4;1Hz");
    assert_eq!(rows(&terminal), ["c  ", "x  ", "y  ", "z  "]);
    terminal.feed(b"\x1b[S");
    assert_eq!(
        rows(&terminal),
        ["c  ", "y  ", "   ", "z  "],
        "SU in a region"
    );
    terminal.feed(b"\x1b[T");
    assert_eq!(
        rows(&terminal),
        ["c  ", "   ", "y  ", "z  "],
        "SD in a region"
    );
    // Counts past the region or the screen blank what they cover and no
    // more.
    terminal.feed(b"\x1b[9S");
    assert_eq!(
        rows(&terminal),
        ["c  ", "   ", "   ", "z  "],
        "SU 9 in a region"
    );
    terminal.feed(b"\x1b[3;1Hy\x1b[9T");
    assert_eq!(
        rows(&terminal),
        ["c  ", "   ", "   ", "z  "],
        "SD 9 in a region"
    );
    terminal.feed(b"\x1b[r\x1b[9T");
    assert_eq!(rows(&terminal), ["   ", "   ", "   ", "   "], "SD 9");
    terminal.feed(b"q\x1b[9S");
    assert_eq!(rows(&terminal), ["   ", "   ", "   ", "   "], "SU 9");
}

/// Screens are equal by the rows they show, wherever the ring has put
/// them.
#[test]
fn screens_showing_the_same_rows_are_equal_wherever_the_ring_turned() {
    let attributes = Attributes::default();
    let mut first = Screen::new_in(&Alloc::new(5), 3, 2, attributes, false).unwrap();
    let mut turned = first.clone();
    turned.scroll_up(0, 3, 1, attributes, false);
    assert_ne!(first.origin, turned.origin);
    assert_eq!(first, turned);
    for screen in [&mut first, &mut turned] {
        screen.set_cell(
            1,
            1,
            Cell {
                scalar: 'x',
                attributes,
            },
        );
    }
    assert_eq!(first, turned);
    turned.set_cell(
        2,
        0,
        Cell {
            scalar: 'y',
            attributes,
        },
    );
    assert_ne!(first, turned);
}

/// A line keeps its cells up to the last that is not a default blank and
/// reads back as it was pushed: blanks erased in a colour are kept, and
/// what was trimmed reads as the default blank to the line's width.
#[test]
fn history_lines_keep_their_text_and_read_back_whole() {
    let blank = Cell::blank(Attributes::default());
    let text = |scalar| Cell {
        scalar,
        attributes: Attributes::default(),
    };
    let painted = Cell::blank(Attributes {
        background: Color::Indexed(4),
        ..Attributes::default()
    });
    let rows: [Vec<Cell>; 5] = [
        vec![text('a'), text('b'), blank, blank, blank, blank],
        vec![blank; 6],
        vec![text('c'), blank, text('d'), painted, blank, blank],
        vec![painted; 6],
        vec![text('e'); 6],
    ];
    let mut history = History::new_in(&Alloc::new(2), true).unwrap();
    for row in &rows {
        history.push_line(row, 0, (row.len(), row.len()), false);
    }
    assert_eq!(history.lines.len(), rows.len());
    let stored: Vec<usize> = history.lines.iter().map(|line| line.stored).collect();
    assert_eq!(stored, [2, 0, 4, 6, 6]);
    assert_eq!(history.stored, 18);
    assert_eq!(history.cells, 30);
    for (line, row) in rows.iter().enumerate() {
        for (column, cell) in row.iter().enumerate() {
            assert_eq!(
                history.line_cell(line, column),
                Some(*cell),
                "{line}:{column}"
            );
        }
        assert_eq!(history.line_cell(line, row.len()), None);
    }
}

/// The arena bounds the cells lines keep, not their width: short lines
/// in a wide grid keep more of them.
#[test]
fn short_lines_keep_more_history_in_the_same_arena() {
    let mut history = History::new_in(&Alloc::new(2), true).unwrap();
    history.arena = Vec::with_capacity(10);
    history.max_cells = 10;
    let mut row = vec![Cell::blank(Attributes::default()); 10];
    for (n, scalar) in "abcdefg".chars().enumerate() {
        row[0].scalar = scalar;
        history.push_line(&row, 0, (row.len(), row.len()), n % 2 == 0);
    }
    // Width alone would have kept one line; seven one-cell lines fit.
    assert_eq!(history.lines.len(), 7);
    assert_eq!(history.stored, 7);
    for (line, scalar) in "abcdefg".chars().enumerate() {
        assert_eq!(
            history.line_cell(line, 0).map(|cell| cell.scalar),
            Some(scalar)
        );
        assert_eq!(
            history.line_cell(line, 9).map(|cell| cell.scalar),
            Some(' ')
        );
    }
    // A full line evicts the oldest until it fits, across the ring's end.
    let mut full = vec![Cell::blank(Attributes::default()); 10];
    full[9].scalar = 'z';
    history.push_line(&full, 0, (full.len(), full.len()), true);
    assert_eq!(history.stored, 10);
    assert_eq!(history.lines.len(), 1);
    assert_eq!(history.line_cell(0, 9).map(|cell| cell.scalar), Some('z'));
    assert_eq!(history.line_cell(0, 0).map(|cell| cell.scalar), Some(' '));
}

/// Every edit keeps each row's extent a bound on its text: what moves
/// cells within a row (ICH, DCH), fills them in a colour (erases, scrolls,
/// line insertions under a set background), copies rows (regions, IL,
/// DL), repeats a character (REP), or remakes the grid (resize, the
/// alternate screen, RIS, DECSTR).
#[test]
fn row_extents_bound_their_text_through_every_edit() {
    let pieces: [&[u8]; 33] = [
        b"abc",
        b"0123456789",
        "\u{4e2d}\u{6587}".as_bytes(),
        b"x\x1b[5b",
        b"\x1bc",
        b"\x1b[!p",
        b"\x1b[44m",
        b"\x1b[m",
        b"\x1b[3@",
        b"\x1b[2P",
        b"\x1b[4X",
        b"\x1b[K",
        b"\x1b[1K",
        b"\x1b[2K",
        b"\x1b[J",
        b"\x1b[2J",
        b"\x1b[2L",
        b"\x1b[M",
        b"\x1b[2S",
        b"\x1b[T",
        b"\x1b[2;4r",
        b"\x1b[r",
        b"\x1b[3;5H",
        b"\x1b[1;1H",
        b"\x1b[5;8H",
        b"\r\n",
        b"\n\n\n",
        b"\x1bM",
        b"\x1b[?7h",
        b"\t",
        b"\x1b[?1049h",
        b"\x1b[?1049l",
        b"\x1b[?7l",
    ];
    let mut seed = 0x6c07_8965_2a3d_51f1_u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..40 {
        let mut terminal = Terminal::new(5, 8).unwrap();
        for _ in 0..200 {
            if next() % 40 == 0 {
                let rows = 2 + next() as usize % 6;
                let columns = 3 + next() as usize % 9;
                terminal.resize(rows, columns).unwrap();
            } else {
                terminal.feed(pieces[next() as usize % pieces.len()]);
            }
            assert_terminal_invariants(&terminal);
        }
    }
}

/// Lines that keep no cells still count their width as text, which bounds
/// what a search expands: a flood of wrapped spaces at the widest grid
/// stays within `MAX_HISTORY_TEXT` of text, oldest evicted first.
#[test]
fn history_text_is_bounded_however_few_cells_lines_keep() {
    let width = 4_096;
    let mut terminal = Terminal::new(1, width).unwrap();
    let row = vec![b' '; width];
    for _ in 0..2100 {
        terminal.feed(&row);
    }
    let history = &terminal.primary.history;
    assert_eq!(history.stored, 0);
    assert_eq!(history.cells, MAX_HISTORY_TEXT);
    assert_eq!(history.lines.len(), MAX_HISTORY_TEXT / width);
    assert_eq!(terminal.history_pushed(), 2099);
    assert_eq!(terminal.history_cells(), MAX_HISTORY_TEXT);
    assert_eq!(terminal.search("x", None, Toward::Older), None);
}

/// Short lines are kept to the line count whatever the width, up to what a
/// search may read, and one line more takes the oldest.
#[test]
fn a_wide_terminal_keeps_as_many_lines_as_a_narrow_one() {
    for (columns, most) in [
        (80, MAX_HISTORY_LINES),
        (128, MAX_HISTORY_LINES),
        (256, MAX_HISTORY_LINES / 2),
    ] {
        let mut terminal = Terminal::new(1, columns).unwrap();
        for _ in 0..most {
            terminal.feed(b"a line of it\r\n");
        }
        assert_eq!(terminal.history_lines(), most, "{columns}");
        terminal.feed(b"\r\n");
        assert_eq!(terminal.history_lines(), most, "{columns}");
        assert_eq!(terminal.history_pushed(), most as u64 + 1);
    }
}

/// A long build's log, 50 characters a line, on a wide window.
#[test]
fn a_long_builds_log_is_kept() {
    let mut terminal = Terminal::new(50, 200).unwrap();
    for _ in 0..20_000 {
        terminal.feed(&[b'x'; 50]);
        terminal.feed(b"\r\n");
    }
    assert!(terminal.history_lines() >= 19_950);
}

/// A line wider than the arena is refused, even one that would keep no
/// cells: a history without room for a row of its grid keeps nothing.
#[test]
fn a_line_wider_than_the_arena_is_refused() {
    let mut history = History::new_in(&Alloc::new(2), true).unwrap();
    history.arena = Vec::with_capacity(10);
    history.max_cells = 10;
    let row = vec![Cell::blank(Attributes::default()); 20];
    history.push_line(&row, 0, (20, 20), false);
    assert!(history.lines.is_empty());
    assert_eq!((history.cells, history.stored), (0, 0));
}

#[test]
fn osc52_is_bounded_write_only_utf8_and_chunk_independent() {
    let stream = b"\x1b]52;c;aGVsbG8g4pyT\x1b\\";
    for split in 0..=stream.len() {
        let mut terminal = Terminal::new(2, 10).unwrap();
        terminal.feed(&stream[..split]);
        terminal.feed(&stream[split..]);
        assert_eq!(terminal.take_clipboard_write().as_deref(), Some("hello ✓"));
        assert!(terminal.take_clipboard_write().is_none());
        assert!(terminal.replies().is_empty());
    }
    for bad in [
        "?", "A", "Zg=", "Zh==", "Zm9=", "Zg===", "Z g==", "/w==", "AA=A",
    ] {
        let mut terminal = Terminal::new(1, 10).unwrap();
        terminal.feed(format!("\x1b]52;c;{bad}\x07OK").as_bytes());
        assert!(terminal.take_clipboard_write().is_none(), "{bad}");
        assert!(terminal.replies().is_empty());
        assert!(terminal.row_text(0).unwrap().starts_with("OK"));
    }
    let mut terminal = Terminal::new(1, 10).unwrap();
    terminal.feed(b"\x1b]52;p;YQ==\x07\x1b]52;c;YQ==\x18");
    assert!(terminal.take_clipboard_write().is_none());
    terminal.feed(b"\x1b]52;;YQ\x07\x1b]52;c;Yg==\x07");
    assert_eq!(
        terminal.take_clipboard_write().as_deref(),
        Some("b"),
        "latest write coalesces"
    );
    terminal.feed(b"\x1b]52;c;\x07");
    assert_eq!(
        terminal.take_clipboard_write().as_deref(),
        Some(""),
        "empty write clears text"
    );
    let exact = format!("{}YQ==", "YWFh".repeat(MAX_CLIPBOARD / 3));
    terminal.feed(format!("\x1b]52;c;{exact}\x07").as_bytes());
    assert_eq!(
        terminal.take_clipboard_write().unwrap().len(),
        MAX_CLIPBOARD
    );
    assert!(
        terminal.osc.capacity() <= 2 * MAX_OSC,
        "its room is given up"
    );
    // A malformed write is ignored; one that was only too large says so.
    terminal.feed(b"\x1b]52;c;?\x07\x1b]52;c;YQ\x18");
    assert!(!terminal.take_clipboard_refused());
    // So is one for another selection, whatever its size, and a cancelled
    // one, whose room goes with it.
    let long = "A".repeat(MAX_CLIPBOARD_OSC + 1);
    terminal.feed(b"\x1b]52;p;");
    terminal.feed(long.as_bytes());
    terminal.feed(b"\x07");
    assert!(!terminal.take_clipboard_refused());
    for cancel in [b"\x18", b"\x1a"] {
        terminal.feed(b"\x1b]52;c;");
        terminal.feed(long.as_bytes());
        terminal.feed(cancel);
        assert!(terminal.take_clipboard_write().is_none());
        assert!(!terminal.take_clipboard_refused());
        assert!(terminal.osc.capacity() <= 2 * MAX_OSC);
    }
    let over = format!("{}YWE=", "YWFh".repeat(MAX_CLIPBOARD / 3));
    terminal.feed(format!("\x1b]52;c;{over}\x07").as_bytes());
    assert!(terminal.take_clipboard_write().is_none());
    assert!(terminal.take_clipboard_refused());
    assert!(!terminal.take_clipboard_refused());
    terminal.feed(format!("\x1b]52;c;{long}\x07\x1b[HOK").as_bytes());
    assert!(terminal.take_clipboard_write().is_none());
    assert!(terminal.take_clipboard_refused());
    assert!(terminal.osc.capacity() <= 2 * MAX_OSC);
    assert!(terminal.row_text(0).unwrap().starts_with("OK"));
}

#[test]
fn ascii_runs_match_single_byte_parsing() {
    let stream = concat!(
        " ~abcdefghi\x1b[3b\r\n\x1b[31mred text\x1b[0m",
        "\r\x1b]133;A\x07prompt\rredraw\x1b[?7l0123456789\x1b[?7h",
        "\x1b(0lqqk\x1b(Bascii\x1b)0\x0exqqx\x0fmore",
        "\x1b[?1049hαβγ ASCII\x1b[?1049l\x1b]8;;https://example.org\x07link text",
        "\x1b]8;;\x07\x7fend"
    );
    for columns in [1, 7, 80] {
        for chunk in [1, 2, 7, 32, 4096] {
            let mut fast = Terminal::new(3, columns).unwrap();
            let mut slow = Terminal::new(3, columns).unwrap();
            for bytes in stream
                .as_bytes()
                .chunks(chunk)
                .chain([&b"\xe2"[..], b"retry ascii"])
            {
                for terminal in [&mut fast, &mut slow] {
                    terminal.primary.damaged_rows.fill(false);
                    terminal.alternate.damaged_rows.fill(false);
                }
                fast.feed(bytes);
                for &byte in bytes {
                    slow.feed_byte(byte);
                }
                assert_eq!(fast, slow, "columns {columns}, chunk {chunk}");
                assert_eq!(fast.primary.extents, slow.primary.extents);
                assert_eq!(fast.alternate.extents, slow.alternate.extents);
            }
        }
    }
}
