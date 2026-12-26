//! The library's pure half: the sidecar's grammar, what a roll lists, and
//! the rule that dates an import. Bytes and names come in, values and
//! lines go out; `main` is where files are opened and written.

use core::fmt;
use td_std::prelude::*;

use crate::tiff::{tag, Reader};

/// A sidecar's first line: the format's name and version.
pub const SIDECAR_HEADER: &str = "td-photo edit 1";
/// What a sidecar adds to its original's name.
pub const SIDECAR_SUFFIX: &str = ".edit";
/// A sidecar past this is refused as a whole.
pub const MAX_SIDECAR_BYTES: usize = 64 * 1024;
/// A sidecar past this many lines, the header counted, is refused as a
/// whole.
pub const MAX_SIDECAR_LINES: usize = 1024;
/// Exposure in hundredths of a stop, at most this magnitude either way.
pub const MAX_EXPOSURE: i32 = 500;
/// Contrast in hundredths, at most this magnitude either way: the tone
/// curve's steepness about middle grey is `2^(contrast / 100)`.
pub const MAX_CONTRAST: i32 = 100;
/// A tonal region's amount (highlights, shadows, whites, blacks) in
/// hundredths, at most this magnitude either way (`look::tone_curve`).
pub const MAX_TONE: i32 = 100;
/// Clarity in hundredths, at most this magnitude either way
/// (`develop::Params::clarity`).
pub const MAX_CLARITY: i32 = 100;
/// Lighting in hundredths, at most this magnitude either way
/// (`develop::Params::lighting`).
pub const MAX_LIGHTING: i32 = 100;
/// The look's intensity in hundredths, from none (0) through the whole
/// look (`DEFAULT_LOOK_INTENSITY`) to twice it (this): the developed pixel
/// is the one before the look moved this share of the way to the look's,
/// past it beyond the whole.
pub const MAX_LOOK_INTENSITY: i32 = 200;
/// The whole look, the intensity an absent key holds.
pub const DEFAULT_LOOK_INTENSITY: i32 = 100;
/// Crop fractions are ten-thousandths of the oriented image.
pub const CROP_UNIT: u32 = 10_000;
/// A crop edge is at least this long (0.05 of the image).
pub const MIN_CROP_EDGE: u32 = 500;
/// A look's stem is at most this many bytes.
pub const MAX_LOOK_STEM: usize = 64;
/// A sidecar key is at most this many bytes.
pub const MAX_KEY: usize = 32;
/// The develop history's line keys: `step-1`, `step-2`, ...
pub const STEP_PREFIX: &str = "step-";
/// A history holds at most this many steps: what earlier versions read, and
/// under the sidecar's bytes. A further one takes an old step's place.
pub const MAX_STEPS: usize = 128;
/// The step key of an auto step, which sets exposure and contrast at once.
pub const AUTO: &str = "auto";
/// The folder an import files a photo under when it has no date.
pub const UNDATED: &str = "undated";
/// The folder under a roll that rejects are moved into.
pub const REJECTED: &str = "rejected";
/// The folder under a roll that exports are written into.
pub const EXPORTED: &str = "exported";

/// Why a sidecar, or one value for it, is refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// More than `MAX_SIDECAR_BYTES`.
    TooLong,
    /// More than `MAX_SIDECAR_LINES`.
    TooManyLines,
    /// Not UTF-8.
    Utf8,
    /// A first line other than `SIDECAR_HEADER`.
    Header,
    /// The numbered line is not `key value`.
    Line(usize),
    /// A known key's value is outside its grammar.
    Value(Key),
    /// A known key appears twice.
    Repeated(Key),
    /// The numbered line is a `step-N` out of sequence, past `MAX_STEPS`,
    /// or not `on|off KEY VALUE` over a develop key.
    Step(usize),
    /// The history holds `MAX_STEPS`, none of which a later one overrides;
    /// a step must go before one comes.
    HistoryFull,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong => write!(f, "sidecar over {} bytes", MAX_SIDECAR_BYTES),
            Self::TooManyLines => write!(f, "sidecar over {} lines", MAX_SIDECAR_LINES),
            Self::Utf8 => f.write_str("sidecar is not UTF-8"),
            Self::Header => write!(f, "first line is not `{SIDECAR_HEADER}`"),
            Self::Line(number) => write!(f, "line {number} is not `key value`"),
            Self::Value(key) => write!(f, "malformed {} value", key.name()),
            Self::Repeated(key) => write!(f, "{} given twice", key.name()),
            Self::Step(number) => write!(f, "line {number} is not the next step"),
            Self::HistoryFull => {
                write!(
                    f,
                    "history holds {MAX_STEPS} steps, all in use; delete one first"
                )
            }
        }
    }
}

impl core::error::Error for Error {}

/// The keys this version knows. Any other key is kept verbatim.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Key {
    Flag,
    Exposure,
    Contrast,
    Crop,
    Look,
    LookIntensity,
    Highlights,
    Shadows,
    Whites,
    Blacks,
    Clarity,
    Lighting,
}

impl Key {
    pub const ALL: &'static [Key] = &[
        Key::Flag,
        Key::Exposure,
        Key::Contrast,
        Key::Crop,
        Key::Look,
        Key::LookIntensity,
        Key::Highlights,
        Key::Shadows,
        Key::Whites,
        Key::Blacks,
        Key::Clarity,
        Key::Lighting,
    ];

    /// The tonal regions' keys, in `look::Tone`'s order.
    pub const TONE: &'static [Key] = &[Key::Highlights, Key::Shadows, Key::Whites, Key::Blacks];

    pub fn name(self) -> &'static str {
        match self {
            Self::Flag => "flag",
            Self::Exposure => "exposure",
            Self::Contrast => "contrast",
            Self::Crop => "crop",
            Self::Look => "look",
            Self::LookIntensity => "look-intensity",
            Self::Highlights => "highlights",
            Self::Shadows => "shadows",
            Self::Whites => "whites",
            Self::Blacks => "blacks",
            Self::Clarity => "clarity",
            Self::Lighting => "lighting",
        }
    }

    pub fn parse(name: &str) -> Option<Key> {
        Self::ALL.iter().copied().find(|key| key.name() == name)
    }

    /// Whether the key is a develop setting, one the history records; the
    /// flag is a cull decision and is not.
    pub fn develops(self) -> bool {
        !matches!(self, Self::Flag)
    }
}

/// What a history step sets: a develop key this version knows; `auto`,
/// exposure and contrast at once, its value `E C` in their grammars, so
/// one undo takes both back; or a key a later version wrote, kept by its
/// name with its value as written and left out of the fold, so that
/// version's edits survive this one's.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StepKey {
    Known(Key),
    Auto,
    Later(String),
}

impl StepKey {
    pub fn name(&self) -> &str {
        match self {
            Self::Known(key) => key.name(),
            Self::Auto => AUTO,
            Self::Later(name) => name,
        }
    }
}

/// An auto step's value, `E C`, as exposure and contrast hundredths.
pub fn auto(text: &str) -> Option<(i32, i32)> {
    let (e, c) = text.split_once(' ')?;
    Some((exposure(e).ok()?, contrast(c).ok()?))
}

/// The value an auto step writes.
pub fn auto_text(exposure: i32, contrast: i32) -> String {
    format!("{} {}", exposure_text(exposure), contrast_text(contrast))
}

/// One step of a photo's develop history: a develop key set to a value or
/// cleared (`None`), and whether it is on. The settings in force are the
/// steps that are on, folded in order, the last word on each key winning.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Step {
    pub on: bool,
    pub key: StepKey,
    pub value: Option<String>,
}

impl Step {
    /// The step as its line's value: `on|off KEY VALUE`, `-` a clear.
    pub fn text(&self) -> String {
        format!(
            "{} {} {}",
            if self.on { "on" } else { "off" },
            self.key.name(),
            self.value.as_deref().unwrap_or("-")
        )
    }

    /// The step a line's value spells, or `None` when it is not one: a
    /// known develop key's value held to its grammar, an auto step's to
    /// `E C` (never a clear), an unknown key's (a later version's) kept as
    /// it is. The flag is never a step.
    fn parse(text: &str) -> Option<Step> {
        let (state, rest) = text.split_once(' ')?;
        let on = match state {
            "on" => true,
            "off" => false,
            _ => return None,
        };
        let (name, value) = rest.split_once(' ')?;
        let key = match Key::parse(name) {
            Some(key) if key.develops() => StepKey::Known(key),
            Some(_) => return None,
            None if name == AUTO => StepKey::Auto,
            None if valid_key(name) && !name.starts_with(STEP_PREFIX) => {
                StepKey::Later(name.to_string())
            }
            None => return None,
        };
        let value = if value == "-" {
            if key == StepKey::Auto {
                return None;
            }
            None
        } else {
            match &key {
                StepKey::Known(key) => check(*key, value).ok()?,
                StepKey::Auto => {
                    auto(value)?;
                }
                StepKey::Later(_) => {}
            }
            Some(value.to_string())
        };
        Some(Step { on, key, value })
    }

    /// What the step gives `key` when it is on: `None` when it does not
    /// set that key, `Some(None)` for a clear.
    fn sets(&self, key: Key) -> Option<Option<String>> {
        match &self.key {
            StepKey::Known(known) if *known == key => Some(self.value.clone()),
            StepKey::Auto => {
                let (exposure, contrast) = auto(self.value.as_deref()?)?;
                match key {
                    Key::Exposure => Some(Some(exposure_text(exposure))),
                    Key::Contrast => Some(Some(contrast_text(contrast))),
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

/// The step number a `step-N` key names: `N` in decimal without a leading
/// zero, from 1.
fn step_number(key: &str) -> Option<usize> {
    let digits = key.strip_prefix(STEP_PREFIX)?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// A cull decision; absent is unflagged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Flag {
    Pick,
    Reject,
}

impl Flag {
    pub fn word(self) -> &'static str {
        match self {
            Self::Pick => "pick",
            Self::Reject => "reject",
        }
    }

    pub fn parse(word: &str) -> Option<Flag> {
        match word {
            "pick" => Some(Self::Pick),
            "reject" => Some(Self::Reject),
            _ => None,
        }
    }
}

/// A crop as fractions of the oriented image, in ten-thousandths.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Crop {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Crop {
    /// Edges at least `MIN_CROP_EDGE`, the box inside the image.
    pub fn new(x: u32, y: u32, width: u32, height: u32) -> Result<Crop, Error> {
        let inside = |start: u32, length: u32| {
            start
                .checked_add(length)
                .is_some_and(|end| end <= CROP_UNIT)
        };
        if width < MIN_CROP_EDGE
            || height < MIN_CROP_EDGE
            || !inside(x, width)
            || !inside(y, height)
        {
            return Err(Error::Value(Key::Crop));
        }
        Ok(Crop {
            x,
            y,
            width,
            height,
        })
    }

    /// `x y w h`, each `D.DDDD`.
    pub fn parse(text: &str) -> Result<Crop, Error> {
        let mut fields = text.split(' ');
        let mut next = || -> Result<u32, Error> {
            fields
                .next()
                .and_then(|field| fraction(field, 4))
                .ok_or(Error::Value(Key::Crop))
        };
        let (x, y, width, height) = (next()?, next()?, next()?, next()?);
        if fields.next().is_some() {
            return Err(Error::Value(Key::Crop));
        }
        Crop::new(x, y, width, height)
    }

    /// The `crop` value as the sidecar writes it.
    pub fn text(self) -> String {
        format!(
            "{} {} {} {}",
            fixed(self.x, 4),
            fixed(self.y, 4),
            fixed(self.width, 4),
            fixed(self.height, 4)
        )
    }
}

/// Exposure from `-D.DD` or `D.DD`, in hundredths of a stop within
/// `MAX_EXPOSURE`; `-0.00` is not a spelling of zero.
pub fn exposure(text: &str) -> Result<i32, Error> {
    hundredths(text, MAX_EXPOSURE).ok_or(Error::Value(Key::Exposure))
}

/// The `exposure` value as the sidecar writes it.
pub fn exposure_text(hundredths: i32) -> String {
    signed_text(hundredths)
}

/// Contrast from `-D.DD` or `D.DD`, in hundredths within `MAX_CONTRAST`,
/// spelled as exposure is.
pub fn contrast(text: &str) -> Result<i32, Error> {
    hundredths(text, MAX_CONTRAST).ok_or(Error::Value(Key::Contrast))
}

/// A tonal region's amount (`key` one of `Key::TONE`) from `-D.DD` or
/// `D.DD`, in hundredths within `MAX_TONE`, spelled as contrast is.
pub fn tone(key: Key, text: &str) -> Result<i32, Error> {
    hundredths(text, MAX_TONE).ok_or(Error::Value(key))
}

/// Clarity from `-D.DD` or `D.DD`, in hundredths within `MAX_CLARITY`,
/// spelled as contrast is.
pub fn clarity(text: &str) -> Result<i32, Error> {
    hundredths(text, MAX_CLARITY).ok_or(Error::Value(Key::Clarity))
}

/// Lighting from `-D.DD` or `D.DD`, in hundredths within `MAX_LIGHTING`,
/// spelled as contrast is.
pub fn lighting(text: &str) -> Result<i32, Error> {
    hundredths(text, MAX_LIGHTING).ok_or(Error::Value(Key::Lighting))
}

/// A tonal region's amount as the sidecar writes it.
pub fn tone_text(hundredths: i32) -> String {
    signed_text(hundredths)
}

/// The `contrast` value as the sidecar writes it.
pub fn contrast_text(hundredths: i32) -> String {
    signed_text(hundredths)
}

/// The look's intensity from `D.DD`, in hundredths within
/// `0..=MAX_LOOK_INTENSITY`.
pub fn look_intensity(text: &str) -> Result<i32, Error> {
    fraction(text, 2)
        .and_then(|value| i32::try_from(value).ok())
        .filter(|value| *value <= MAX_LOOK_INTENSITY)
        .ok_or(Error::Value(Key::LookIntensity))
}

/// The `look-intensity` value as the sidecar writes it.
pub fn look_intensity_text(hundredths: i32) -> String {
    signed_text(hundredths.clamp(0, MAX_LOOK_INTENSITY))
}

/// `-D.DD` or `D.DD` in hundredths, at most `max` either way; `-0.00` is
/// not a spelling of zero.
fn hundredths(text: &str, max: i32) -> Option<i32> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let magnitude = fraction(digits, 2)
        .and_then(|value| i32::try_from(value).ok())
        .filter(|value| *value <= max && !(negative && *value == 0))?;
    Some(if negative { -magnitude } else { magnitude })
}

fn signed_text(hundredths: i32) -> String {
    let sign = if hundredths < 0 { "-" } else { "" };
    format!("{sign}{}", fixed(hundredths.unsigned_abs(), 2))
}

/// The look a sidecar sets for no look at all, over the user's default
/// look (`effective_look`): never a look file's stem.
pub const NO_LOOK: &str = "none";

/// The default look file's first line (`parse_default_look`).
pub const DEFAULT_LOOK_HEADER: &str = "td-photo default-look 1";

/// The look a photo develops with: the sidecar's (`own`), none for
/// `NO_LOOK`, else the user's `default` when the sidecar sets none.
pub fn effective_look<'a>(own: Option<&'a str>, default: Option<&'a str>) -> Option<&'a str> {
    match own {
        Some(NO_LOOK) => None,
        Some(stem) => Some(stem),
        None => default.filter(|stem| *stem != NO_LOOK),
    }
}

/// The default look file's stem: `DEFAULT_LOOK_HEADER`, then one `look
/// STEM` line, a look stem and not `NO_LOOK`; why it is refused
/// otherwise.
pub fn parse_default_look(bytes: &[u8]) -> Result<String, &'static str> {
    let text = core::str::from_utf8(bytes).map_err(|_| "not UTF-8")?;
    let mut lines = text.lines();
    if lines.next() != Some(DEFAULT_LOOK_HEADER) {
        return Err("first line is not `td-photo default-look 1`");
    }
    let stem = match (
        lines.next().and_then(|line| line.strip_prefix("look ")),
        lines.next(),
    ) {
        (Some(stem), None) => stem,
        _ => return Err("not one `look STEM` line after the header"),
    };
    if !valid_look(stem) || stem == NO_LOOK {
        return Err("not a look stem");
    }
    Ok(stem.to_string())
}

/// The default look file for `stem`.
pub fn default_look_text(stem: &str) -> String {
    format!("{DEFAULT_LOOK_HEADER}\nlook {stem}\n")
}

/// A look's file stem: 1 to `MAX_LOOK_STEM` bytes of ASCII letters, digits,
/// `-`, `_` and `.`, not starting with `.`.
pub fn valid_look(stem: &str) -> bool {
    // A bare `-` is the clear sentinel everywhere a look is set (the verb,
    // the action, a history step), so it cannot name a look.
    !stem.is_empty()
        && stem != "-"
        && stem.len() <= MAX_LOOK_STEM
        && !stem.starts_with('.')
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

/// A metered spot's place on one axis, `D.DDDD` within `0..=1` as a
/// crop's edges are written, in `CROP_UNIT`s.
pub fn spot_fraction(text: &str) -> Option<u32> {
    fraction(text, 4).filter(|value| *value <= CROP_UNIT)
}

/// `D.F...`: one integer digit and exactly `decimals` fraction digits, as
/// an integer in units of `10^-decimals`.
fn fraction(text: &str, decimals: u32) -> Option<u32> {
    let (whole, part) = text.split_once('.')?;
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(whole, 1) || !digits(part, decimals as usize) {
        return None;
    }
    let scale = 10u32.checked_pow(decimals)?;
    let whole: u32 = whole.parse().ok()?;
    let part: u32 = part.parse().ok()?;
    whole.checked_mul(scale)?.checked_add(part)
}

/// `value` in units of `10^-decimals` as `D.F...`.
fn fixed(value: u32, decimals: u32) -> String {
    let scale = 10u32.checked_pow(decimals).unwrap_or(u32::MAX);
    let width = decimals as usize;
    format!("{}.{:0width$}", value / scale, value % scale)
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_KEY
        && key.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn check(key: Key, value: &str) -> Result<(), Error> {
    let ok = match key {
        Key::Flag => Flag::parse(value).is_some(),
        Key::Exposure => exposure(value).is_ok(),
        Key::Contrast => contrast(value).is_ok(),
        Key::Crop => Crop::parse(value).is_ok(),
        Key::Look => valid_look(value),
        Key::LookIntensity => look_intensity(value).is_ok(),
        Key::Highlights | Key::Shadows | Key::Whites | Key::Blacks => tone(key, value).is_ok(),
        Key::Clarity => clarity(value).is_ok(),
        Key::Lighting => lighting(value).is_ok(),
    };
    if ok {
        Ok(())
    } else {
        Err(Error::Value(key))
    }
}

/// One photo's edits: the header, then `key value` lines in the order the file
/// had them, then the develop history's `step-N` lines. Known keys are
/// validated; any other line is kept verbatim and rewritten in place, so a
/// later version's values survive this one's edit. The develop keys (every
/// known key but the flag) are the history's summary: what its steps that are on
/// fold to, rewritten from it whenever it changes, so a reader that knows only
/// the keys sees the settings in force. A file with a history is read by it;
/// one without and with develop keys (an earlier write) seeds a step per key,
/// so every edit from then on is a step.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Sidecar {
    lines: Vec<(String, String)>,
    steps: Vec<Step>,
}

impl Sidecar {
    /// A sidecar's bytes, refused as a whole at the first fault.
    pub fn parse(bytes: &[u8]) -> Result<Sidecar, Error> {
        if bytes.len() > MAX_SIDECAR_BYTES {
            return Err(Error::TooLong);
        }
        let text = core::str::from_utf8(bytes).map_err(|_| Error::Utf8)?;
        // The newline ending the last line is not an empty line after it.
        let mut lines = text.strip_suffix('\n').unwrap_or(text).split('\n');
        if lines.next() != Some(SIDECAR_HEADER) {
            return Err(Error::Header);
        }
        let mut sidecar = Sidecar::default();
        for (index, line) in lines.enumerate() {
            let number = index + 2;
            if number > MAX_SIDECAR_LINES {
                return Err(Error::TooManyLines);
            }
            let (key, value) = line.split_once(' ').ok_or(Error::Line(number))?;
            if !valid_key(key)
                || value.is_empty()
                || value.starts_with(' ')
                || value.ends_with(' ')
                || value.chars().any(char::is_control)
            {
                return Err(Error::Line(number));
            }
            if let Some(known) = Key::parse(key) {
                if sidecar.get(known).is_some() {
                    return Err(Error::Repeated(known));
                }
                check(known, value)?;
            } else if key.starts_with(STEP_PREFIX) {
                let next = sidecar.steps.len() + 1;
                if step_number(key) != Some(next) || next > MAX_STEPS {
                    return Err(Error::Step(number));
                }
                let step = Step::parse(value).ok_or(Error::Step(number))?;
                sidecar.steps.push(step);
                continue;
            }
            sidecar.lines.push((key.to_string(), value.to_string()));
        }
        if sidecar.steps.is_empty() {
            sidecar.seed();
        } else {
            sidecar.derive();
        }
        Ok(sidecar)
    }

    /// The history of a file written before there was one: a step per
    /// develop key the file holds, in the file's order.
    fn seed(&mut self) {
        for (name, value) in &self.lines {
            if let Some(key) = Key::parse(name).filter(|key| key.develops()) {
                self.steps.push(Step {
                    on: true,
                    key: StepKey::Known(key),
                    value: Some(value.clone()),
                });
            }
        }
    }

    /// Rewrites the develop keys from the history: each the last value a
    /// step that is on gives it (an auto step giving exposure and
    /// contrast), set in place or appended, or dropped when no step sets
    /// it.
    fn derive(&mut self) {
        for key in Key::ALL.iter().copied().filter(|key| key.develops()) {
            let value = self
                .steps
                .iter()
                .rev()
                .filter(|step| step.on)
                .find_map(|step| step.sets(key))
                .flatten();
            self.set_line(key, value.as_deref());
        }
    }

    fn set_line(&mut self, key: Key, value: Option<&str>) {
        let Some(value) = value else {
            self.lines.retain(|(name, _)| name != key.name());
            return;
        };
        match self.lines.iter_mut().find(|(name, _)| name == key.name()) {
            Some(line) => line.1 = value.to_string(),
            None => self.lines.push((key.name().to_string(), value.to_string())),
        }
    }

    /// The develop history, oldest first.
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    /// Takes the last step back, `false` when there is none.
    pub fn undo(&mut self) -> bool {
        let taken = self.steps.pop().is_some();
        if taken {
            self.derive();
        }
        taken
    }

    /// Turns step `index` off or back on; `false` when there is no such
    /// step.
    pub fn toggle_step(&mut self, index: usize) -> bool {
        let Some(step) = self.steps.get_mut(index) else {
            return false;
        };
        step.on = !step.on;
        self.derive();
        true
    }

    /// Deletes step `index`, the later ones closing up; `false` when there
    /// is no such step.
    pub fn delete_step(&mut self, index: usize) -> bool {
        if index >= self.steps.len() {
            return false;
        }
        self.steps.remove(index);
        self.derive();
        true
    }

    /// What the lines take as text after the header, counted without
    /// making it: what a roll's sidecar budget holds.
    pub fn bytes(&self) -> usize {
        let lines: usize = self
            .lines
            .iter()
            .map(|(key, value)| key.len() + value.len() + 2)
            .sum();
        let steps: usize = self
            .steps
            .iter()
            .enumerate()
            .map(|(index, step)| {
                // `step-N on|off KEY VALUE\n`, the value `-` when cleared.
                let state = if step.on { "on".len() } else { "off".len() };
                let value = step.value.as_ref().map_or(1, String::len);
                STEP_PREFIX.len()
                    + decimal_width(index + 1)
                    + 1
                    + state
                    + 1
                    + step.key.name().len()
                    + 1
                    + value
                    + 1
            })
            .sum();
        lines + steps
    }

    fn get(&self, key: Key) -> Option<&str> {
        self.lines
            .iter()
            .find(|(name, _)| name == key.name())
            .map(|(_, value)| value.as_str())
    }

    pub fn flag(&self) -> Option<Flag> {
        self.get(Key::Flag).and_then(Flag::parse)
    }

    /// Hundredths of a stop.
    pub fn exposure(&self) -> Option<i32> {
        self.get(Key::Exposure)
            .and_then(|value| exposure(value).ok())
    }

    /// Hundredths, `2^(contrast / 100)` the tone curve's steepness.
    pub fn contrast(&self) -> Option<i32> {
        self.get(Key::Contrast)
            .and_then(|value| contrast(value).ok())
    }

    /// Hundredths of a tonal region, `key` one of `Key::TONE`; `None`
    /// when absent or another key.
    pub fn tone_amount(&self, key: Key) -> Option<i32> {
        Key::TONE
            .contains(&key)
            .then(|| self.get(key).and_then(|value| tone(key, value).ok()))
            .flatten()
    }

    /// Hundredths of clarity.
    pub fn clarity(&self) -> Option<i32> {
        self.get(Key::Clarity).and_then(|value| clarity(value).ok())
    }

    /// Hundredths of lighting.
    pub fn lighting(&self) -> Option<i32> {
        self.get(Key::Lighting)
            .and_then(|value| lighting(value).ok())
    }

    /// The tonal regions, each zero when absent.
    pub fn tone(&self) -> crate::look::Tone {
        let at = |key| self.tone_amount(key).unwrap_or(0);
        crate::look::Tone {
            highlights: at(Key::Highlights),
            shadows: at(Key::Shadows),
            whites: at(Key::Whites),
            blacks: at(Key::Blacks),
        }
    }

    pub fn crop(&self) -> Option<Crop> {
        self.get(Key::Crop)
            .and_then(|value| Crop::parse(value).ok())
    }

    pub fn look(&self) -> Option<&str> {
        self.get(Key::Look)
    }

    /// Hundredths of the look applied, `DEFAULT_LOOK_INTENSITY` (the
    /// whole look) when the key is absent.
    pub fn look_intensity(&self) -> i32 {
        self.get(Key::LookIntensity)
            .and_then(|value| look_intensity(value).ok())
            .unwrap_or(DEFAULT_LOOK_INTENSITY)
    }

    /// The value a known key has, as written.
    pub fn value(&self, key: Key) -> Option<&str> {
        self.get(key)
    }

    /// Every line but the history's, in order, known and unknown alike.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.lines
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
    }

    /// Makes place for a step in a full history: the oldest step that a
    /// later one in force overrides goes, the one overridden earliest
    /// first, so the picture and every undo back to that point stay as
    /// they are. A later version's step is never taken for overridden, and
    /// with none to take the history is full.
    fn make_room(&mut self) -> Result<(), Error> {
        if self.steps.len() < MAX_STEPS {
            return Ok(());
        }
        let overridden_at = |at: usize| {
            let step = self.steps.get(at)?;
            Key::ALL
                .iter()
                .filter(|key| step.sets(**key).is_some())
                .map(|key| {
                    self.steps
                        .iter()
                        .skip(at + 1)
                        .position(|later| later.on && later.sets(*key).is_some())
                })
                .try_fold(None, |last, next| Some(last.max(Some(next?))))?
                .map(|after| at + after)
        };
        let (_, oldest) = (0..self.steps.len())
            .filter_map(|at| Some((overridden_at(at)?, at)))
            .min()
            .ok_or(Error::HistoryFull)?;
        self.steps.remove(oldest);
        Ok(())
    }

    /// Sets a known key, or clears it with `None`. The flag is set in
    /// place, appended if absent. A develop key is a step of the history:
    /// when the last step is on and sets the same key to a value, that
    /// step takes the new value (a run of exposure nudges, crops or looks
    /// is one step, undone as one); otherwise one is added, a full
    /// history making place for it (`make_room`). A clear is its own step,
    /// never taken up and never taking a value up, so undoing it brings
    /// the value back. A value the key already holds is no step, nor is
    /// the whole look set on an absent look intensity, which holds it. The
    /// keys are rewritten from the history. The value is held to the key's
    /// grammar, the same one `parse` holds a file to.
    pub fn set(&mut self, key: Key, value: Option<&str>) -> Result<(), Error> {
        if let Some(value) = value {
            check(key, value)?;
        }
        if !key.develops() {
            self.set_line(key, value);
            return Ok(());
        }
        if self.get(key) == value {
            return Ok(());
        }
        // An absent intensity is the whole look already.
        if key == Key::LookIntensity
            && self.get(key).is_none()
            && value.and_then(|text| look_intensity(text).ok()) == Some(DEFAULT_LOOK_INTENSITY)
        {
            return Ok(());
        }
        let value = value.map(str::to_string);
        match self.steps.last_mut() {
            Some(last)
                if last.on
                    && last.key == StepKey::Known(key)
                    && last.value.is_some()
                    && value.is_some() =>
            {
                last.value = value;
            }
            _ => {
                self.make_room()?;
                self.steps.push(Step {
                    on: true,
                    key: StepKey::Known(key),
                    value,
                });
            }
        }
        self.derive();
        Ok(())
    }

    /// Adds `delta` hundredths to the exposure, contrast, a tonal region
    /// (`Key::TONE`), the clarity, the lighting or the look intensity,
    /// clamped to the key's range, as
    /// `set` sets it; another key is refused as a value outside its
    /// grammar.
    pub fn nudge(&mut self, key: Key, delta: i32) -> Result<(), Error> {
        let (current, range, text): (_, _, fn(i32) -> String) = match key {
            Key::Exposure => (
                self.exposure().unwrap_or(0),
                (-MAX_EXPOSURE, MAX_EXPOSURE),
                exposure_text,
            ),
            Key::Contrast => (
                self.contrast().unwrap_or(0),
                (-MAX_CONTRAST, MAX_CONTRAST),
                contrast_text,
            ),
            Key::LookIntensity => (
                self.look_intensity(),
                (0, MAX_LOOK_INTENSITY),
                look_intensity_text,
            ),
            Key::Clarity => (
                self.clarity().unwrap_or(0),
                (-MAX_CLARITY, MAX_CLARITY),
                tone_text,
            ),
            Key::Lighting => (
                self.lighting().unwrap_or(0),
                (-MAX_LIGHTING, MAX_LIGHTING),
                tone_text,
            ),
            _ if Key::TONE.contains(&key) => (
                self.tone_amount(key).unwrap_or(0),
                (-MAX_TONE, MAX_TONE),
                tone_text,
            ),
            _ => return Err(Error::Value(key)),
        };
        let next = current.saturating_add(delta).clamp(range.0, range.1);
        // A clamp to the value in force is no step.
        if next == current {
            return Ok(());
        }
        self.set(key, Some(&text(next)))
    }

    /// Sets exposure and contrast at once as one auto step, undone as
    /// one: when the last step is an auto step that is on it takes the
    /// new values (auto run again, say after a crop), otherwise one is
    /// added, a full history making place for it. Values the keys already
    /// hold (an absent key holding zero) are no step. Each is held to its
    /// key's range.
    pub fn auto(&mut self, exposure: i32, contrast: i32) -> Result<(), Error> {
        let text = auto_text(exposure, contrast);
        if auto(&text).is_none() {
            let key = if self::exposure(&exposure_text(exposure)).is_err() {
                Key::Exposure
            } else {
                Key::Contrast
            };
            return Err(Error::Value(key));
        }
        if self.exposure().unwrap_or(0) == exposure && self.contrast().unwrap_or(0) == contrast {
            return Ok(());
        }
        match self.steps.last_mut() {
            Some(last) if last.on && last.key == StepKey::Auto => last.value = Some(text),
            _ => {
                self.make_room()?;
                self.steps.push(Step {
                    on: true,
                    key: StepKey::Auto,
                    value: Some(text),
                });
            }
        }
        self.derive();
        Ok(())
    }

    /// Back to the camera's defaults: the history cleared, and with it
    /// every develop key; the flag, a cull decision, and
    /// any unknown line kept.
    pub fn reset(&mut self) {
        self.steps.clear();
        self.lines
            .retain(|(name, _)| Key::parse(name).is_none_or(|key| key == Key::Flag));
    }

    /// The file's text: the header, then the lines, then the history's
    /// `step-N` lines, each ended by a newline.
    pub fn text(&self) -> String {
        let mut out = String::from(SIDECAR_HEADER);
        out.push('\n');
        for (key, value) in &self.lines {
            out.push_str(key);
            out.push(' ');
            out.push_str(value);
            out.push('\n');
        }
        for (index, step) in self.steps.iter().enumerate() {
            out.push_str(STEP_PREFIX);
            out.push_str(&(index + 1).to_string());
            out.push(' ');
            out.push_str(&step.text());
            out.push('\n');
        }
        out
    }
}

/// The digits a number takes in decimal.
fn decimal_width(mut n: usize) -> usize {
    let mut width = 1;
    while n >= 10 {
        n /= 10;
        width += 1;
    }
    width
}

/// Whether a name is an original a roll lists: the `nef` or `NEF`
/// extension on a stem, so temporaries (`NAME.part`) and dotfiles are not,
/// and no control character, so a listing's rows stay rows.
pub fn is_original(name: &str) -> bool {
    name.strip_suffix(".nef")
        .or_else(|| name.strip_suffix(".NEF"))
        .is_some_and(|stem| !stem.is_empty() && !stem.starts_with('.'))
        && !name.chars().any(char::is_control)
}

/// The sidecar's name beside an original.
pub fn sidecar_name(original: &str) -> String {
    format!("{original}{SIDECAR_SUFFIX}")
}

/// Which photos a listing shows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Filter {
    All,
    Picks,
    Rejects,
    Unflagged,
}

impl Filter {
    /// The filter's word, as the window's `state` and filter strip spell
    /// it; for
    /// the three `list` can switch to, its switch is `--WORD`.
    pub fn word(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Picks => "picks",
            Self::Rejects => "rejects",
            Self::Unflagged => "unflagged",
        }
    }

    pub fn admits(self, flag: Option<Flag>) -> bool {
        match self {
            Self::All => true,
            Self::Picks => flag == Some(Flag::Pick),
            Self::Rejects => flag == Some(Flag::Reject),
            Self::Unflagged => flag.is_none(),
        }
    }
}

/// The roll folder an import files a photo under, from its
/// `DateTimeOriginal`: `YYYY/YYYY-MM-DD` when the value is exactly
/// `YYYY:MM:DD HH:MM:SS` naming a calendar date and a time of day, or
/// `undated` when it is absent or anything else (the blanks a camera whose
/// clock was never set writes, a truncated or suffixed value, February
/// 30th).
pub fn roll_folder(taken: Option<&str>) -> String {
    let Some(taken) = taken else {
        return UNDATED.to_string();
    };
    let bytes = taken.as_bytes();
    let number = |range: core::ops::Range<usize>| {
        bytes
            .get(range)
            .filter(|digits| digits.iter().all(u8::is_ascii_digit))
            .and_then(|digits| core::str::from_utf8(digits).ok())
            .and_then(|digits| digits.parse::<u32>().ok())
    };
    let separator = |at: usize, byte: u8| bytes.get(at) == Some(&byte);
    let shaped = bytes.len() == 19
        && separator(4, b':')
        && separator(7, b':')
        && separator(10, b' ')
        && separator(13, b':')
        && separator(16, b':');
    let date = (number(0..4), number(5..7), number(8..10));
    let time = (number(11..13), number(14..16), number(17..19));
    match (shaped, date, time) {
        (true, (Some(year), Some(month), Some(day)), (Some(hour), Some(minute), Some(second)))
            if (1900..=2999).contains(&year)
                && days_in(year, month).is_some_and(|days| (1..=days).contains(&day))
                && hour < 24
                && minute < 60
                && second < 60 =>
        {
            format!("{year:04}/{year:04}-{month:02}-{day:02}")
        }
        _ => UNDATED.to_string(),
    }
}

/// Days in a month of the Gregorian calendar, none for a month there is
/// not.
fn days_in(year: u32, month: u32) -> Option<u32> {
    let days = td_civil::days_in_month(i32::try_from(year).ok()?, u8::try_from(month).ok()?)?;
    Some(u32::from(days))
}

/// `DateTimeOriginal` from a TIFF-shaped file's Exif IFD, when it has one.
/// Only the two IFDs on that path are read, so a file that is not a whole
/// NEF still dates itself.
pub fn taken(data: &[u8]) -> Option<String> {
    let (reader, first) = Reader::new(data, 0).ok()?;
    let ifd0 = reader.ifd(first).ok()?;
    let offset = reader.integer(ifd0.find(tag::EXIF_IFD)?, 0).ok()?;
    let exif = reader.ifd(offset).ok()?;
    let value = reader.ascii(exif.find(tag::DATE_TIME_ORIGINAL)?).ok()?;
    Some(value.to_string())
}
