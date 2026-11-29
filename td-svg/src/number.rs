//! SVG's number, length and list syntax (SVG 2 §4.2, path data's
//! number grammar), read without allocating.

/// The largest magnitude a coordinate or length keeps, half of
/// `MAX_VALUE` so a size between two stays within it; past it a number
/// is clamped (DESIGN.md §3).
pub(crate) const MAX_COORDINATE: f64 = crate::MAX_VALUE as f64 / 2.0;

pub(crate) fn clamp(value: f64) -> f64 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(-MAX_COORDINATE, MAX_COORDINATE)
    }
}

/// A cursor over attribute text.
pub(crate) struct Scanner<'a> {
    bytes: &'a [u8],
    text: &'a str,
    at: usize,
}

pub(crate) fn wsp(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')
}

impl<'a> Scanner<'a> {
    pub(crate) fn new(text: &'a str) -> Self {
        Self {
            bytes: text.as_bytes(),
            text,
            at: 0,
        }
    }

    pub(crate) fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    pub(crate) fn bump(&mut self) {
        self.at = self.at.saturating_add(1);
    }

    pub(crate) fn done(&self) -> bool {
        self.at >= self.bytes.len()
    }

    pub(crate) fn skip_wsp(&mut self) {
        while self.peek().is_some_and(wsp) {
            self.bump();
        }
    }

    /// White space, at most one comma, white space: whether a comma was.
    pub(crate) fn skip_comma_wsp(&mut self) -> bool {
        self.skip_wsp();
        if self.peek() == Some(b',') {
            self.bump();
            self.skip_wsp();
            return true;
        }
        false
    }

    /// Whether a number may start here.
    pub(crate) fn at_number(&self) -> bool {
        self.peek()
            .is_some_and(|b| b.is_ascii_digit() || matches!(b, b'.' | b'+' | b'-'))
    }

    /// A number, finite and clamped; none, consuming nothing, if there is
    /// not one here.
    pub(crate) fn number(&mut self) -> Option<f64> {
        let start = self.at;
        let mut at = start;
        let byte = |at: usize| self.bytes.get(at).copied();
        if matches!(byte(at), Some(b'+' | b'-')) {
            at += 1;
        }
        let digits = |mut at: usize| {
            while byte(at).is_some_and(|b| b.is_ascii_digit()) {
                at += 1;
            }
            at
        };
        let whole = digits(at);
        let mut end = whole;
        let mut any = whole > at;
        // A point takes digits after it: `1.` is the number 1 and a
        // stray point.
        if byte(end) == Some(b'.') {
            let fraction = digits(end + 1);
            if fraction > end + 1 {
                any = true;
                end = fraction;
            }
        }
        if !any {
            return None;
        }
        if matches!(byte(end), Some(b'e' | b'E')) {
            let mut exponent = end + 1;
            if matches!(byte(exponent), Some(b'+' | b'-')) {
                exponent += 1;
            }
            let after = digits(exponent);
            if after > exponent {
                end = after;
            }
        }
        let value: f64 = self.text.get(start..end)?.parse().ok()?;
        if !value.is_finite() {
            return None;
        }
        self.at = end;
        Some(clamp(value))
    }

    /// An arc flag: one `0` or `1`.
    pub(crate) fn flag(&mut self) -> Option<bool> {
        let flag = match self.peek()? {
            b'0' => false,
            b'1' => true,
            _ => return None,
        };
        self.bump();
        Some(flag)
    }

    /// The rest, from here.
    pub(crate) fn rest(&self) -> &'a str {
        self.text.get(self.at..).unwrap_or("")
    }

    /// Consumes `word` if it is next, exactly: SVG's function names are
    /// case-sensitive.
    pub(crate) fn word(&mut self, word: &str) -> bool {
        let end = self.at.saturating_add(word.len());
        let found = self.text.get(self.at..end) == Some(word);
        if found {
            self.at = end;
        }
        found
    }
}

/// A length's unit, resolved where it can be.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Length {
    /// User units (CSS px).
    User(f64),
    /// Of the reference the attribute names.
    Percent(f64),
}

impl Length {
    /// In user units, a percentage of `reference`, clamped.
    pub(crate) fn of(self, reference: f32) -> f64 {
        match self {
            Self::User(value) => value,
            Self::Percent(value) => clamp(value / 100.0 * f64::from(reference)),
        }
    }
}

/// The px in one `unit`, an absolute or font-relative one at its initial
/// font size; none for another.
pub(crate) fn unit_px(unit: &str) -> Option<f64> {
    let units: &[(&str, f64)] = &[
        ("", 1.0),
        ("px", 1.0),
        ("in", 96.0),
        ("cm", 96.0 / 2.54),
        ("mm", 96.0 / 25.4),
        ("q", 96.0 / 101.6),
        ("pt", 96.0 / 72.0),
        ("pc", 16.0),
        ("em", 16.0),
        ("rem", 16.0),
        ("ex", 8.0),
    ];
    units
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(unit))
        .map(|(_, px)| *px)
}

/// A whole attribute as one length, white space about it.
pub(crate) fn length(text: &str) -> Option<Length> {
    let mut scan = Scanner::new(text);
    scan.skip_wsp();
    let value = scan.number()?;
    let rest = scan
        .rest()
        .trim_end_matches(|c: char| c.is_ascii() && wsp(c as u8));
    if rest == "%" {
        return Some(Length::Percent(value));
    }
    let px = unit_px(rest)?;
    Some(Length::User(clamp(value * px)))
}

/// A whole attribute as one absolute length in px, none for a
/// percentage or anything else.
pub(crate) fn absolute(text: &str) -> Option<f64> {
    match length(text)? {
        Length::User(value) => Some(value),
        Length::Percent(_) => None,
    }
}

/// A whole attribute as numbers separated by commas or white space, up
/// to `out`'s length: how many, or none if anything else is in it.
pub(crate) fn numbers(text: &str, out: &mut [f64]) -> Option<usize> {
    let mut scan = Scanner::new(text);
    scan.skip_wsp();
    let mut count = 0;
    let mut comma = false;
    while !scan.done() {
        let slot = out.get_mut(count)?;
        *slot = scan.number()?;
        count += 1;
        comma = scan.skip_comma_wsp();
    }
    (!comma).then_some(count)
}

/// A number or percentage, as a fraction for a percentage: offsets and
/// opacities.
pub(crate) fn fraction(text: &str) -> Option<f64> {
    match length(text)? {
        Length::Percent(value) => Some(value / 100.0),
        Length::User(value) => {
            let mut scan = Scanner::new(text);
            scan.skip_wsp();
            scan.number()?;
            // A bare number, no unit.
            scan.rest().trim().is_empty().then_some(value)
        }
    }
}
