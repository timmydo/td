//! CSS Color 4 §9 and §13, Color 5 §3. Keep a mix in its own space
//! until the outermost color is reduced to the renderer's sRGB bytes.
use super::Specified;
use super::{byte, function, hex, named, part, Color, Component, Error, Part, Token};
use crate::{syntax, values::MAX_ABSOLUTE_VALUE};
use td_alloc::{BudgetShared, BudgetVec};
use td_math::f64::{atan2, cbrt, hypot, pow, sin_cos};

pub const MAX_COLOR_DEPTH: usize = 8;
pub const MAX_COLOR_PARTS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Space {
    Srgb,
    Linear,
    Lab,
    Lch,
}
use Space::*;

#[derive(Debug, Clone, Copy)]
pub(super) struct Sample {
    space: Space,
    channels: [f64; 3],
    alpha: f64,
}

fn angle(h: f64) -> f64 {
    let h = h % 360.0;
    if h < 0.0 {
        h + 360.0
    } else {
        h
    }
}

pub(super) fn ok(parts: [Part; 3], polar: bool, alpha: f64) -> Option<Sample> {
    let component = |p, scale: f64| match p {
        Part::Number(v) => Some(v),
        Part::Percent(v) => Some(v * (scale / 100.0)),
        Part::None => Some(0.0),
        _ => None,
    };
    let [l, a, b] = parts;
    let light = component(l, 1.0)?.clamp(0.0, 1.0);
    let a = component(a, 0.4)?.clamp(-MAX_ABSOLUTE_VALUE, MAX_ABSOLUTE_VALUE);
    let (space, channels) = if polar {
        let hue = match b {
            Part::Number(v) | Part::Angle(v) => angle(v),
            Part::None => 0.0,
            _ => return None,
        };
        (Lch, [light, a.max(0.0), hue])
    } else {
        let b = component(b, 0.4)?.clamp(-MAX_ABSOLUTE_VALUE, MAX_ABSOLUTE_VALUE);
        (Lab, [light, a, b])
    };
    Some(Sample {
        space,
        channels,
        alpha: alpha.clamp(0.0, 1.0),
    })
}

fn linear(c: f64) -> f64 {
    if c.abs() <= 0.04045 {
        c / 12.92
    } else {
        pow((c.abs() + 0.055) / 1.055, 2.4).copysign(c)
    }
}

fn gamma(c: f64) -> f64 {
    if c.abs() <= 0.0031308 {
        c * 12.92
    } else {
        (1.055 * pow(c.abs(), 1.0 / 2.4) - 0.055).copysign(c)
    }
}

// The D65 linear sRGB → LMS → Oklab transform and its inverse.
fn to_lab([r, g, b]: [f64; 3]) -> [f64; 3] {
    let l = cbrt(0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b);
    let m = cbrt(0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b);
    let s = cbrt(0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b);
    [
        0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
        1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
        0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s,
    ]
}

fn from_lab([light, a, b]: [f64; 3]) -> [f64; 3] {
    let cube = |v: f64| v * v * v;
    let l = cube(light + 0.3963377774 * a + 0.2158037573 * b);
    let m = cube(light - 0.1055613458 * a - 0.0638541728 * b);
    let s = cube(light - 0.0894841775 * a - 1.291485548 * b);
    [
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s,
    ]
}

impl Sample {
    pub(super) fn rgb(rgb: [f64; 3], alpha: f64) -> Self {
        Self {
            space: Srgb,
            channels: rgb.map(|v| v.clamp(0.0, 255.0) / 255.0),
            alpha: alpha.clamp(0.0, 1.0),
        }
    }
    fn bytes(c: Color) -> Self {
        Self::rgb(
            [c.red, c.green, c.blue].map(f64::from),
            f64::from(c.alpha) / 255.0,
        )
    }
    fn convert(self, target: Space) -> Self {
        if self.space == target {
            return self;
        }
        let source = self.channels;
        let lab = || match self.space {
            Lab => source,
            Lch => {
                let [l, c, h] = source;
                let (sin, cos) = sin_cos(h.to_radians());
                [l, c * cos, c * sin]
            }
            Linear => to_lab(source),
            Srgb => to_lab(source.map(linear)),
        };
        let channels = match target {
            Lab => lab(),
            Lch => {
                let [l, a, b] = lab();
                [l, hypot(a, b), angle(atan2(b, a).to_degrees())]
            }
            Linear | Srgb => {
                let rgb = match self.space {
                    Srgb => source.map(linear),
                    Linear => source,
                    _ => from_lab(lab()),
                };
                if target == Srgb {
                    rgb.map(gamma)
                } else {
                    rgb
                }
            }
        };
        Self {
            space: target,
            channels,
            ..self
        }
    }
    fn display(self) -> Color {
        let [light, ..] = self.channels;
        let rgb = if matches!(self.space, Lab | Lch) && (light <= 0.0 || light >= 1.0) {
            [light.clamp(0.0, 1.0); 3]
        } else {
            self.convert(Srgb).channels
        };
        let [red, green, blue] = rgb.map(|v| byte(255.0 * v));
        Color {
            red,
            green,
            blue,
            alpha: byte(255.0 * self.alpha),
        }
    }
    fn interpolate(self, other: Self, [s, t]: [f64; 2], hue: &str) -> Self {
        let alpha = self.alpha * s + other.alpha * t;
        let blend = |a, b| {
            if alpha == 0.0 {
                0.0
            } else {
                (a * self.alpha * s + b * other.alpha * t) / alpha
            }
        };
        let [x, y, z] = self.channels;
        let [u, v, w] = other.channels;
        let last = if self.space == Lch {
            if y <= 0.000004 {
                w
            } else if v <= 0.000004 {
                z
            } else {
                let d = w - z;
                let delta = match hue {
                    "increasing" if d < 0.0 => d + 360.0,
                    "decreasing" if d > 0.0 => d - 360.0,
                    "longer" if d > 0.0 && d < 180.0 => d - 360.0,
                    "longer" if d <= 0.0 && d > -180.0 => d + 360.0,
                    "shorter" if d > 180.0 => d - 360.0,
                    "shorter" if d < -180.0 => d + 360.0,
                    _ => d,
                };
                angle(z + t * delta)
            }
        } else {
            blend(z, w)
        };
        Self {
            space: self.space,
            channels: [blend(x, u), blend(y, v), last],
            alpha,
        }
    }
}

// A fixed light palette, including one link color independent of history.
pub(super) fn system(name: &str) -> Option<Color> {
    let key = syntax::keyword(
        name,
        &[
            "accentcolor",
            "accentcolortext",
            "activetext",
            "buttonborder",
            "buttonface",
            "buttontext",
            "canvas",
            "canvastext",
            "field",
            "fieldtext",
            "graytext",
            "highlight",
            "highlighttext",
            "linktext",
            "mark",
            "marktext",
            "selecteditem",
            "selecteditemtext",
            "visitedtext",
        ],
    )?;
    let [red, green, blue] = match key {
        "accentcolor" | "highlight" | "selecteditem" => [0, 90, 180],
        "activetext" => [255, 0, 0],
        "buttonborder" | "graytext" => [112, 112, 112],
        "buttonface" => [239, 239, 239],
        "canvas" | "field" | "accentcolortext" | "highlighttext" | "selecteditemtext" => [255; 3],
        "linktext" | "visitedtext" => [0, 0, 238],
        "mark" => [255, 255, 0],
        _ => [0; 3],
    };
    Some(Color {
        red,
        green,
        blue,
        alpha: 255,
    })
}

fn method(values: &[Component]) -> Option<(Space, &'static str)> {
    let mut words = values.iter().filter(|c| !c.whitespace());
    let space = match syntax::keyword(
        words.next()?.ident()?,
        &["srgb", "srgb-linear", "oklab", "oklch"],
    )? {
        "srgb" => Srgb,
        "srgb-linear" => Linear,
        "oklab" => Lab,
        _ => Lch,
    };
    let Some(hue) = words.next() else {
        return Some((space, "shorter"));
    };
    let mode = syntax::keyword(
        hue.ident()?,
        &["shorter", "longer", "increasing", "decreasing"],
    )?;
    (space == Lch && words.next()?.ident()?.eq_ignore_ascii_case("hue") && words.next().is_none())
        .then_some((space, mode))
}

fn item(values: &[Component]) -> Result<Option<(&Component, Option<f64>)>, Error> {
    let mut terms = values.iter().filter(|c| !c.whitespace());
    let Some(a) = terms.next() else {
        return Ok(None);
    };
    let Some(b) = terms.next() else {
        return Ok(Some((a, None)));
    };
    if terms.next().is_some() {
        return Ok(None);
    }
    for (p, c) in [(b, a), (a, b)] {
        if let Some(Part::Percent(n)) = part(p)? {
            return Ok((0.0..=100.0).contains(&n).then_some((c, Some(n))));
        }
    }
    Ok(None)
}

// Only a mix containing currentcolor needs the element. Save its numeric
// steps, not a token tree to reparse on every matching element.
#[derive(Debug)]
enum Op {
    Current,
    Fixed(Sample),
    Convert(Space),
    Blend([f64; 2], &'static str),
    Fade(f64),
}
#[derive(Debug)]
pub(crate) struct Mix(BudgetVec<Op>);
impl Mix {
    pub(crate) fn weight(&self) -> usize {
        self.0.len()
    }
    pub(crate) fn compute(&self, current: Color) -> Result<Color, Error> {
        let mut stack = [None; MAX_COLOR_DEPTH + 1];
        let mut used = 0usize;
        for op in &self.0 {
            match op {
                Op::Current | Op::Fixed(_) => {
                    let value = if let Op::Fixed(value) = op {
                        *value
                    } else {
                        Sample::bytes(current)
                    };
                    *stack.get_mut(used).ok_or(Error::InvalidContext)? = Some(value);
                    used += 1;
                }
                _ => {
                    let top = used.checked_sub(1).ok_or(Error::InvalidContext)?;
                    let value = stack
                        .get_mut(top)
                        .and_then(Option::take)
                        .ok_or(Error::InvalidContext)?;
                    let next = match *op {
                        Op::Convert(space) => value.convert(space),
                        Op::Blend(t, hue) => {
                            used = top;
                            let prev = stack
                                .get_mut(used.checked_sub(1).ok_or(Error::InvalidContext)?)
                                .and_then(Option::take)
                                .ok_or(Error::InvalidContext)?;
                            prev.interpolate(value, t, hue)
                        }
                        Op::Fade(mult) => Sample {
                            alpha: value.alpha * mult,
                            ..value
                        },
                        _ => return Err(Error::InvalidContext),
                    };
                    *stack.get_mut(used - 1).ok_or(Error::InvalidContext)? = Some(next);
                }
            }
        }
        stack
            .first()
            .copied()
            .flatten()
            .filter(|_| used == 1)
            .map(Sample::display)
            .ok_or(Error::InvalidContext)
    }
}

pub(super) fn compile(value: &Component) -> Result<Specified, Error> {
    let Component::Function { values, .. } = value else {
        return Err(Error::InvalidContext);
    };
    let memory = values.budget();
    let mut steps = BudgetVec::new(memory)?;
    let mut eval = Eval {
        parts: 0,
        current: Color::BLACK,
        relative: false,
        record: Some(&mut steps),
    };
    eval.read(value, 0)?.ok_or(Error::InvalidContext)?;
    Ok(Specified::Mix(BudgetShared::new(memory, Mix(steps))?))
}

struct Eval<'a> {
    record: Option<&'a mut BudgetVec<Op>>,
    parts: usize,
    current: Color,
    relative: bool,
}
impl Eval<'_> {
    fn emit(&mut self, op: Op) -> Result<(), Error> {
        if let Some(steps) = &mut self.record {
            steps.try_push(op)?;
        }
        Ok(())
    }
    fn mix(&mut self, values: &[Component], depth: usize) -> Result<Option<Sample>, Error> {
        if depth > MAX_COLOR_DEPTH {
            return Err(Error::Limit("MAX_COLOR_DEPTH"));
        }
        let mut groups = values.splitn(2, |v| v.delim(','));
        let mut items = values;
        let (space, hue) = match syntax::trim(values).split_first() {
            Some((v, _)) if v.ident().is_some_and(|s| s.eq_ignore_ascii_case("in")) => {
                let Some((_, rest)) = groups.next().and_then(|g| syntax::trim(g).split_first())
                else {
                    return Ok(None);
                };
                let Some(m) = method(rest) else {
                    return Ok(None);
                };
                let Some(rest) = groups.next() else {
                    return Ok(None);
                };
                items = rest;
                m
            }
            _ => (Lab, "shorter"),
        };
        let mut given = 0.0;
        let mut missing = 0;
        let groups = || items.split(|v| v.delim(','));
        for (i, group) in groups().enumerate() {
            if i + self.parts >= MAX_COLOR_PARTS {
                return Err(Error::Limit("MAX_COLOR_PARTS"));
            }
            let Some((_, weight)) = item(group)? else {
                return Ok(None);
            };
            match weight {
                Some(n) => given += n,
                None => missing += 1,
            }
        }
        if given == 0.0 && missing == 0 {
            return Ok(None);
        }
        let fill = (100.0 - given).max(0.0) / f64::from(missing.max(1));
        let mut result: Option<Sample> = None;
        let mut total = 0.0;
        for group in groups() {
            let Some((value, weight)) = item(group)? else {
                return Ok(None);
            };
            let Some(sample) = self.read(value, depth)? else {
                return Ok(None);
            };
            self.emit(Op::Convert(space))?;
            let sample = sample.convert(space);
            let weight = weight.unwrap_or(fill);
            let prior = total;
            total += weight;
            let progress = if total == 0.0 {
                [0.5; 2]
            } else {
                [prior / total, weight / total]
            };
            result = Some(match result {
                None => sample,
                Some(prev) => {
                    self.emit(Op::Blend(progress, hue))?;
                    prev.interpolate(sample, progress, hue)
                }
            });
        }
        if let Some(c) = &mut result {
            let mult = (total / 100.0).min(1.0);
            self.emit(Op::Fade(mult))?;
            c.alpha *= mult;
        }
        Ok(result)
    }

    fn read(&mut self, value: &Component, depth: usize) -> Result<Option<Sample>, Error> {
        if self.parts == MAX_COLOR_PARTS {
            return Err(Error::Limit("MAX_COLOR_PARTS"));
        }
        self.parts += 1;
        let c = match value {
            Component::Token(Token::Ident(name)) if name.eq_ignore_ascii_case("currentcolor") => {
                self.relative = true;
                self.emit(Op::Current)?;
                return Ok(Some(Sample::bytes(self.current)));
            }
            Component::Token(Token::Ident(name)) if name.eq_ignore_ascii_case("transparent") => {
                Some(Sample::bytes(Color::TRANSPARENT))
            }
            Component::Token(Token::Ident(name)) => {
                named(name).or_else(|| system(name)).map(Sample::bytes)
            }
            Component::Token(Token::Hash { value, .. }) => hex(value).map(Sample::bytes),
            Component::Function { name, values } if name.eq_ignore_ascii_case("color-mix") => {
                return self.mix(values, depth + 1);
            }
            Component::Function { name, values } => function(name, values)?,
            _ => None,
        };
        if let Some(sample) = c {
            self.emit(Op::Fixed(sample))?;
        }
        Ok(c)
    }
}

pub(crate) fn resolve(value: &Component, current: Color) -> Result<Option<(Color, bool)>, Error> {
    let mut eval = Eval {
        parts: 0,
        current,
        relative: false,
        record: None,
    };
    Ok(eval
        .read(value, 0)?
        .map(|sample| (sample.display(), eval.relative)))
}
