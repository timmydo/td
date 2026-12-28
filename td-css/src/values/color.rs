//! sRGB colours from CSS Color 4, and the layers of the CSS Backgrounds 3
//! `background` shorthand. See DESIGN.md §4.
use super::background::Given;
use super::{number, Color, ComputedValue, Property, Specified, MAX_ABSOLUTE_VALUE};
use crate::calc::{self, Scalar};
use crate::syntax::{self, Component, Token};
use crate::Error;
mod modern;
pub(super) use modern::resolve;
pub(crate) use modern::Mix;
pub use modern::{MAX_COLOR_DEPTH, MAX_COLOR_PARTS};

/// CSS Color 4 §6.1, sorted by name for binary search.
const NAMED: &[(&str, u32)] = &[
    ("aliceblue", 0xf0f8ff),
    ("antiquewhite", 0xfaebd7),
    ("aqua", 0x00ffff),
    ("aquamarine", 0x7fffd4),
    ("azure", 0xf0ffff),
    ("beige", 0xf5f5dc),
    ("bisque", 0xffe4c4),
    ("black", 0x000000),
    ("blanchedalmond", 0xffebcd),
    ("blue", 0x0000ff),
    ("blueviolet", 0x8a2be2),
    ("brown", 0xa52a2a),
    ("burlywood", 0xdeb887),
    ("cadetblue", 0x5f9ea0),
    ("chartreuse", 0x7fff00),
    ("chocolate", 0xd2691e),
    ("coral", 0xff7f50),
    ("cornflowerblue", 0x6495ed),
    ("cornsilk", 0xfff8dc),
    ("crimson", 0xdc143c),
    ("cyan", 0x00ffff),
    ("darkblue", 0x00008b),
    ("darkcyan", 0x008b8b),
    ("darkgoldenrod", 0xb8860b),
    ("darkgray", 0xa9a9a9),
    ("darkgreen", 0x006400),
    ("darkgrey", 0xa9a9a9),
    ("darkkhaki", 0xbdb76b),
    ("darkmagenta", 0x8b008b),
    ("darkolivegreen", 0x556b2f),
    ("darkorange", 0xff8c00),
    ("darkorchid", 0x9932cc),
    ("darkred", 0x8b0000),
    ("darksalmon", 0xe9967a),
    ("darkseagreen", 0x8fbc8f),
    ("darkslateblue", 0x483d8b),
    ("darkslategray", 0x2f4f4f),
    ("darkslategrey", 0x2f4f4f),
    ("darkturquoise", 0x00ced1),
    ("darkviolet", 0x9400d3),
    ("deeppink", 0xff1493),
    ("deepskyblue", 0x00bfff),
    ("dimgray", 0x696969),
    ("dimgrey", 0x696969),
    ("dodgerblue", 0x1e90ff),
    ("firebrick", 0xb22222),
    ("floralwhite", 0xfffaf0),
    ("forestgreen", 0x228b22),
    ("fuchsia", 0xff00ff),
    ("gainsboro", 0xdcdcdc),
    ("ghostwhite", 0xf8f8ff),
    ("gold", 0xffd700),
    ("goldenrod", 0xdaa520),
    ("gray", 0x808080),
    ("green", 0x008000),
    ("greenyellow", 0xadff2f),
    ("grey", 0x808080),
    ("honeydew", 0xf0fff0),
    ("hotpink", 0xff69b4),
    ("indianred", 0xcd5c5c),
    ("indigo", 0x4b0082),
    ("ivory", 0xfffff0),
    ("khaki", 0xf0e68c),
    ("lavender", 0xe6e6fa),
    ("lavenderblush", 0xfff0f5),
    ("lawngreen", 0x7cfc00),
    ("lemonchiffon", 0xfffacd),
    ("lightblue", 0xadd8e6),
    ("lightcoral", 0xf08080),
    ("lightcyan", 0xe0ffff),
    ("lightgoldenrodyellow", 0xfafad2),
    ("lightgray", 0xd3d3d3),
    ("lightgreen", 0x90ee90),
    ("lightgrey", 0xd3d3d3),
    ("lightpink", 0xffb6c1),
    ("lightsalmon", 0xffa07a),
    ("lightseagreen", 0x20b2aa),
    ("lightskyblue", 0x87cefa),
    ("lightslategray", 0x778899),
    ("lightslategrey", 0x778899),
    ("lightsteelblue", 0xb0c4de),
    ("lightyellow", 0xffffe0),
    ("lime", 0x00ff00),
    ("limegreen", 0x32cd32),
    ("linen", 0xfaf0e6),
    ("magenta", 0xff00ff),
    ("maroon", 0x800000),
    ("mediumaquamarine", 0x66cdaa),
    ("mediumblue", 0x0000cd),
    ("mediumorchid", 0xba55d3),
    ("mediumpurple", 0x9370db),
    ("mediumseagreen", 0x3cb371),
    ("mediumslateblue", 0x7b68ee),
    ("mediumspringgreen", 0x00fa9a),
    ("mediumturquoise", 0x48d1cc),
    ("mediumvioletred", 0xc71585),
    ("midnightblue", 0x191970),
    ("mintcream", 0xf5fffa),
    ("mistyrose", 0xffe4e1),
    ("moccasin", 0xffe4b5),
    ("navajowhite", 0xffdead),
    ("navy", 0x000080),
    ("oldlace", 0xfdf5e6),
    ("olive", 0x808000),
    ("olivedrab", 0x6b8e23),
    ("orange", 0xffa500),
    ("orangered", 0xff4500),
    ("orchid", 0xda70d6),
    ("palegoldenrod", 0xeee8aa),
    ("palegreen", 0x98fb98),
    ("paleturquoise", 0xafeeee),
    ("palevioletred", 0xdb7093),
    ("papayawhip", 0xffefd5),
    ("peachpuff", 0xffdab9),
    ("peru", 0xcd853f),
    ("pink", 0xffc0cb),
    ("plum", 0xdda0dd),
    ("powderblue", 0xb0e0e6),
    ("purple", 0x800080),
    ("rebeccapurple", 0x663399),
    ("red", 0xff0000),
    ("rosybrown", 0xbc8f8f),
    ("royalblue", 0x4169e1),
    ("saddlebrown", 0x8b4513),
    ("salmon", 0xfa8072),
    ("sandybrown", 0xf4a460),
    ("seagreen", 0x2e8b57),
    ("seashell", 0xfff5ee),
    ("sienna", 0xa0522d),
    ("silver", 0xc0c0c0),
    ("skyblue", 0x87ceeb),
    ("slateblue", 0x6a5acd),
    ("slategray", 0x708090),
    ("slategrey", 0x708090),
    ("snow", 0xfffafa),
    ("springgreen", 0x00ff7f),
    ("steelblue", 0x4682b4),
    ("tan", 0xd2b48c),
    ("teal", 0x008080),
    ("thistle", 0xd8bfd8),
    ("tomato", 0xff6347),
    ("turquoise", 0x40e0d0),
    ("violet", 0xee82ee),
    ("wheat", 0xf5deb3),
    ("white", 0xffffff),
    ("whitesmoke", 0xf5f5f5),
    ("yellow", 0xffff00),
    ("yellowgreen", 0x9acd32),
];
const LONGEST_NAME: usize = 20;

fn named(name: &str) -> Option<Color> {
    if name.len() > LONGEST_NAME {
        return None;
    }
    let index = NAMED
        .binary_search_by(|(entry, _)| {
            let lower = name.bytes().map(|b| b.to_ascii_lowercase());
            entry.bytes().cmp(lower)
        })
        .ok()?;
    let (_, value) = NAMED.get(index)?;
    let [_, red, green, blue] = value.to_be_bytes();
    Some(Color {
        red,
        green,
        blue,
        alpha: 255,
    })
}

/// One color value; None is any other value.
pub(super) fn parse_color(values: &[Component]) -> Result<Option<Specified>, Error> {
    let [value] = values else {
        return Ok(None);
    };
    if value
        .ident()
        .is_some_and(|s| s.eq_ignore_ascii_case("currentcolor"))
    {
        return Ok(Some(Specified::CurrentColor));
    }
    Ok(match resolve(value, Color::BLACK)? {
        Some((_, true)) => Some(modern::compile(value)?),
        Some((color, false)) => Some(Specified::Ready(ComputedValue::Color(color))),
        None => None,
    })
}

fn hex(value: &str) -> Option<Color> {
    if !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let channels = match value.len() {
        3 | 4 => value.len(),
        6 | 8 => value.len() / 2,
        _ => return None,
    };
    let mut bytes = [0u8, 0, 0, 255];
    for (index, byte) in bytes.iter_mut().take(channels).enumerate() {
        *byte = if value.len() <= 4 {
            u8::from_str_radix(value.get(index..index + 1)?, 16).ok()? * 17
        } else {
            u8::from_str_radix(value.get(index * 2..index * 2 + 2)?, 16).ok()?
        };
    }
    let [red, green, blue, alpha] = bytes;
    Some(Color {
        red,
        green,
        blue,
        alpha,
    })
}

/// One argument of rgb()/hsl(). An angle is already in degrees.
#[derive(Clone, Copy)]
enum Part {
    Number(f64),
    Percent(f64),
    Angle(f64),
    None,
}

fn part(value: &Component) -> Result<Option<Part>, Error> {
    Ok(match value {
        Component::Token(Token::Number(n)) => number(&n.representation).map(Part::Number),
        Component::Token(Token::Percentage(n)) => number(&n.representation).map(Part::Percent),
        Component::Token(Token::Dimension(n, unit)) => {
            let Some(n) = number(&n.representation) else {
                return Ok(None);
            };
            // Reduce whole turns first so a large finite angle stays finite.
            let degrees = match syntax::keyword(unit, &["deg", "grad", "rad", "turn"]) {
                Some("deg") => n % 360.0,
                Some("grad") => n % 400.0 * 0.9,
                Some("rad") => (n % core::f64::consts::TAU).to_degrees(),
                Some("turn") => n % 1.0 * 360.0,
                _ => return Ok(None),
            };
            Some(Part::Angle(degrees))
        }
        Component::Token(Token::Ident(name)) if name.eq_ignore_ascii_case("none") => {
            Some(Part::None)
        }
        Component::Function { .. } => match calc::scalar(value)? {
            Some(Scalar::Number(n)) => Some(Part::Number(n)),
            Some(Scalar::Percent(n)) => Some(Part::Percent(n)),
            None => None,
        },
        _ => None,
    })
}

/// Three channels, separators and alpha; a value with more significant
/// components is invalid without the rest being inspected.
const MAX_COLOR_ARGUMENTS: usize = 7;

/// CSS Color 4 §5, §7 and §9. Only RGB and HSL take legacy commas.
fn function(name: &str, values: &[Component]) -> Result<Option<modern::Sample>, Error> {
    let Some(kind) = syntax::keyword(name, &["rgb", "rgba", "hsl", "hsla", "oklab", "oklch"])
    else {
        return Ok(None);
    };
    let mut slots: [Option<&Component>; MAX_COLOR_ARGUMENTS] = [None; MAX_COLOR_ARGUMENTS];
    let mut count = 0;
    for value in values.iter().filter(|v| !v.whitespace()) {
        let Some(slot) = slots.get_mut(count) else {
            return Ok(None);
        };
        *slot = Some(value);
        count += 1;
    }
    let legacy = slots.iter().flatten().any(|v| v.delim(','));
    if legacy && matches!(kind, "oklab" | "oklch") {
        return Ok(None);
    }
    let (channels_at, separators_at, alpha_at, separator) = if legacy {
        ([0, 2, 4], [1, 3, 5], 6, ',')
    } else {
        ([0, 1, 2], [3, 3, 3], 4, '/')
    };
    let has_alpha = count == alpha_at + 1;
    if !has_alpha && count != alpha_at - 1 {
        return Ok(None);
    }
    let at = |index: usize| slots.get(index).copied().flatten();
    for index in separators_at.into_iter().filter(|index| *index < count) {
        if !at(index).is_some_and(|v| v.delim(separator)) {
            return Ok(None);
        }
    }
    let mut parts = [Part::None; 3];
    for (out, index) in parts.iter_mut().zip(channels_at) {
        let Some(value) = at(index) else {
            return Ok(None);
        };
        let Some(found) = part(value)? else {
            return Ok(None);
        };
        *out = found;
    }
    let alpha = if has_alpha {
        let Some(value) = at(alpha_at) else {
            return Ok(None);
        };
        match part(value)? {
            Some(Part::Number(n)) => n,
            Some(Part::Percent(n)) => n / 100.0,
            Some(Part::None) if !legacy => 0.0,
            _ => return Ok(None),
        }
    } else {
        1.0
    };
    if matches!(kind, "oklab" | "oklch") {
        return Ok(modern::ok(parts, kind == "oklch", alpha));
    }
    let [first, second, third] = parts;
    let rgb = if matches!(kind, "hsl" | "hsla") {
        let hue = match first {
            Part::Number(n) | Part::Angle(n) => n,
            Part::None if !legacy => 0.0,
            _ => return Ok(None),
        };
        let mut sl = [0.0; 2];
        for (out, value) in sl.iter_mut().zip([second, third]) {
            *out = match value {
                Part::Percent(n) => n,
                Part::Number(n) if !legacy => n,
                Part::None if !legacy => 0.0,
                _ => return Ok(None),
            };
        }
        let [saturation, lightness] = sl;
        hsl_to_rgb(hue, saturation, lightness).map(|n| n * 255.0)
    } else {
        // Legacy channels are all numbers or all percentages (§4.1.2).
        if legacy
            && !(parts.iter().all(|p| matches!(p, Part::Number(_)))
                || parts.iter().all(|p| matches!(p, Part::Percent(_))))
        {
            return Ok(None);
        }
        let mut rgb = [0.0; 3];
        for (out, value) in rgb.iter_mut().zip(parts) {
            *out = match value {
                Part::Number(n) => n,
                Part::Percent(n) => n * 255.0 / 100.0,
                Part::None if !legacy => 0.0,
                _ => return Ok(None),
            };
        }
        rgb
    };
    Ok(Some(modern::Sample::rgb(rgb, alpha)))
}

/// Clamps a channel to [0, 255] and rounds it to the nearest integer,
/// halves toward +∞ (CSS Color 4 §5.1).
fn byte(n: f64) -> u8 {
    // number() and calc::scalar() admit only finite input, so n is never
    // NaN (an infinite channel product clamps). The sum lies in
    // [0.5, 255.5], where the truncating cast equals floor, which core
    // does not yet stabilize; 255.5 truncates to 255.
    (n.clamp(0.0, 255.0) + 0.5) as u8
}

/// CSS Color 4 §7.1. Negative saturation clamps to zero (§7); other
/// magnitudes clamp to MAX_ABSOLUTE_VALUE so the arithmetic stays finite,
/// and channels outside sRGB's gamut clamp in `byte`. Channels are [0, 1].
fn hsl_to_rgb(hue: f64, saturation: f64, lightness: f64) -> [f64; 3] {
    let mut hue = hue % 360.0;
    if hue < 0.0 {
        hue += 360.0;
    }
    let saturation = saturation.clamp(0.0, MAX_ABSOLUTE_VALUE) / 100.0;
    let lightness = lightness.clamp(-MAX_ABSOLUTE_VALUE, MAX_ABSOLUTE_VALUE) / 100.0;
    let a = saturation * lightness.min(1.0 - lightness);
    let f = |n: f64| {
        let k = (n + hue / 30.0) % 12.0;
        lightness - a * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0)
    };
    [f(0.0), f(8.0), f(4.0)]
}

/// The image functions a background layer takes: a URL, fetching
/// nothing, and the gradients `image` computes. Conic gradients,
/// image-set() and the rest stay invalid, so a page's earlier fallback
/// colour survives the cascade where td-page would paint none of them.
const IMAGE_FUNCTIONS: &[&str] = &[
    "url",
    "src",
    "linear-gradient",
    "repeating-linear-gradient",
    "radial-gradient",
    "repeating-radial-gradient",
];
/// CSS Values 4 §6 and CSS Containment 3's container length units,
/// accepted in skipped position/size slots.
const LENGTH_UNITS: &[&str] = &[
    "px", "cm", "mm", "q", "in", "pt", "pc", "em", "rem", "ex", "rex", "cap", "rcap", "ch", "rch",
    "ic", "ric", "lh", "rlh", "vw", "svw", "lvw", "dvw", "vh", "svh", "lvh", "dvh", "vi", "svi",
    "lvi", "dvi", "vb", "svb", "lvb", "dvb", "vmin", "svmin", "lvmin", "dvmin", "vmax", "svmax",
    "lvmax", "dvmax", "cqw", "cqh", "cqi", "cqb", "cqmin", "cqmax",
];
/// Math functions a skipped slot steps over whole; the syntax layer already
/// balanced and bounded their contents.
const MATH_FUNCTIONS: &[&str] = &["calc", "min", "max", "clamp"];
const REPEATS: &[&str] = &["repeat", "space", "round", "no-repeat"];

fn image(value: &Component) -> bool {
    match value {
        Component::Token(Token::Url(_)) => true,
        Component::Function { name, .. } => syntax::keyword(name, IMAGE_FUNCTIONS).is_some(),
        _ => false,
    }
}

/// A <length-percentage> in a slot nothing stores: any CSS Values 4 length
/// unit, a percentage, bare zero, or a math function stepped over whole.
/// `nonnegative` refuses a negative token.
fn offset(value: &Component, nonnegative: bool) -> bool {
    let n = match value {
        Component::Token(Token::Number(n)) => {
            return number(&n.representation).is_some_and(|n| n == 0.0);
        }
        Component::Token(Token::Percentage(n)) => &n.representation,
        Component::Token(Token::Dimension(n, unit))
            if syntax::keyword(unit, LENGTH_UNITS).is_some() =>
        {
            &n.representation
        }
        Component::Function { name, .. } => {
            return syntax::keyword(name, MATH_FUNCTIONS).is_some();
        }
        _ => return false,
    };
    number(n).is_some_and(|n| !(nonnegative && n < 0.0))
}

#[derive(Clone, Copy, PartialEq)]
enum Place {
    Horizontal,
    Vertical,
    Center,
    Offset,
}

fn place(value: &Component) -> Option<Place> {
    if let Some(name) = value.ident() {
        return match syntax::keyword(name, &["left", "right", "top", "bottom", "center"]) {
            Some("left" | "right") => Some(Place::Horizontal),
            Some("top" | "bottom") => Some(Place::Vertical),
            Some(_) => Some(Place::Center),
            None => None,
        };
    }
    offset(value, false).then_some(Place::Offset)
}

/// CSS Backgrounds 3 §2.6 <bg-position> over one to four places.
fn position(places: &[Place]) -> bool {
    use Place::*;
    let x = |p: Place| matches!(p, Horizontal | Center);
    let y = |p: Place| matches!(p, Vertical | Center);
    match places {
        [_] => true,
        [a, b] => {
            (matches!(a, Horizontal | Center | Offset) && matches!(b, Vertical | Center | Offset))
                || (y(*a) && x(*b))
        }
        _ => {
            // [center | [left|right] <offset>?] && [center | [top|bottom] <offset>?]
            let mut groups = [Center; 2];
            let mut count = 0;
            let mut rest = places;
            while let Some((first, tail)) = rest.split_first() {
                if *first == Offset {
                    return false;
                }
                let Some(group) = groups.get_mut(count) else {
                    return false;
                };
                *group = *first;
                count += 1;
                rest = tail;
                if *first != Center {
                    if let Some((Offset, tail)) = rest.split_first() {
                        rest = tail;
                    }
                }
            }
            let [a, b] = groups;
            count == 2 && ((x(a) && y(b)) || (y(a) && x(b)))
        }
    }
}

/// A background layer's parts: its colour, which only the final layer
/// may carry, its image, and the components of its position, size,
/// repeat style and boxes, for the longhands `background` sets.
#[derive(Default)]
struct LayerParts<'a> {
    color: Option<Specified>,
    image: Option<&'a Component>,
    position: Given<'a>,
    size: Given<'a>,
    repeat: Given<'a>,
    origin: Given<'a>,
    clip: Given<'a>,
}

/// One layer of CSS Backgrounds 3 §2.10 `background`; None is an
/// invalid layer. One box sets its origin and clip, two its origin then
/// its clip.
fn layer(values: &[Component], last: bool) -> Result<Option<LayerParts<'_>>, Error> {
    let mut items = values.iter().filter(|v| !v.whitespace()).peekable();
    let (mut image_seen, mut position_seen, mut repeat_seen, mut attachment_seen) =
        (false, false, false, false);
    let mut boxes = 0;
    let mut parts = LayerParts::default();
    let mut empty = true;
    while let Some(value) = items.next() {
        empty = false;
        let word = value.ident().and_then(|name| {
            syntax::keyword(
                name,
                &[
                    "none",
                    "repeat-x",
                    "repeat-y",
                    "repeat",
                    "space",
                    "round",
                    "no-repeat",
                    "scroll",
                    "fixed",
                    "local",
                    "border-box",
                    "padding-box",
                    "content-box",
                ],
            )
        });
        let seen = match word {
            Some("none") => &mut image_seen,
            Some("repeat-x" | "repeat-y") => {
                parts.repeat.add(value);
                &mut repeat_seen
            }
            Some(word) if REPEATS.contains(&word) => {
                parts.repeat.add(value);
                if let Some(next) = items.next_if(|v| {
                    v.ident()
                        .is_some_and(|n| syntax::keyword(n, REPEATS).is_some())
                }) {
                    parts.repeat.add(next);
                }
                &mut repeat_seen
            }
            Some("scroll" | "fixed" | "local") => &mut attachment_seen,
            Some(_) => {
                boxes += 1;
                match boxes {
                    1 => {
                        parts.origin.add(value);
                        parts.clip.add(value);
                    }
                    2 => {
                        parts.clip = Given::default();
                        parts.clip.add(value);
                    }
                    _ => return Ok(None),
                }
                continue;
            }
            None if image(value) => {
                parts.image = Some(value);
                &mut image_seen
            }
            None => {
                if let Some(first) = place(value) {
                    let mut places = [first; 4];
                    let mut count = 1;
                    parts.position.add(value);
                    while let Some(next) = items.peek() {
                        let Some(found) = place(next) else {
                            break;
                        };
                        let Some(slot) = places.get_mut(count) else {
                            return Ok(None);
                        };
                        *slot = found;
                        count += 1;
                        parts.position.add(next);
                        items.next();
                    }
                    if !places.get(..count).is_some_and(position) {
                        return Ok(None);
                    }
                    if items.next_if(|v| v.delim('/')).is_some()
                        && !size(&mut items, &mut parts.size)
                    {
                        return Ok(None);
                    }
                    &mut position_seen
                } else {
                    let Some(found) = parse_color(core::slice::from_ref(value))? else {
                        return Ok(None);
                    };
                    if !last || parts.color.is_some() {
                        return Ok(None);
                    }
                    parts.color = Some(found);
                    continue;
                }
            }
        };
        if core::mem::replace(seen, true) {
            return Ok(None);
        }
    }
    Ok((!empty).then_some(parts))
}

/// CSS Backgrounds 3 §2.9 <bg-size> after a position's slash, its
/// components put in `part`.
fn size<'a>(
    items: &mut core::iter::Peekable<impl Iterator<Item = &'a Component>>,
    part: &mut Given<'a>,
) -> bool {
    let size_value = |value: &Component| {
        value
            .ident()
            .is_some_and(|n| n.eq_ignore_ascii_case("auto"))
            || offset(value, true)
    };
    let Some(first) = items.next() else {
        return false;
    };
    part.add(first);
    if first
        .ident()
        .is_some_and(|n| syntax::keyword(n, &["cover", "contain"]).is_some())
    {
        return true;
    }
    if !size_value(first) {
        return false;
    }
    if let Some(next) = items.next_if(|next| size_value(next)) {
        part.add(next);
    }
    true
}

/// The `background` shorthand's longhands: background-color, the final
/// layer's colour else initial; background-image, each layer's image in
/// order, `none` where none has one, its URLs `sheet`'s; and each layer's
/// position, size, repeat style, origin and clip, its initial value where
/// it gives none, or one td-css does not compute (a unit of CSS Values 4
/// td-css has not, a min(), max() or clamp()). None is an invalid
/// declaration, as is one of more than `MAX_LAYERS` layers.
pub(super) fn background(
    values: &[Component],
    sheet: Option<u16>,
    memory: &td_alloc::Budget,
) -> Result<Option<td_alloc::BudgetVec<(Property, Specified)>>, Error> {
    const MOST: usize = super::MAX_LAYERS;
    let mut images: [Option<&Component>; MOST] = [None; MOST];
    let mut places = [[Given::default(); MOST]; 5];
    let mut count = 0usize;
    let mut layers = values.split(|v| v.delim(',')).peekable();
    let mut color = None;
    while let Some(values) = layers.next() {
        let last = layers.peek().is_none();
        let Some(parts) = layer(values, last)? else {
            return Ok(None);
        };
        color = parts.color;
        let Some(slot) = images.get_mut(count) else {
            return Ok(None);
        };
        *slot = parts.image;
        let each = [
            parts.position,
            parts.size,
            parts.repeat,
            parts.origin,
            parts.clip,
        ];
        for (list, part) in places.iter_mut().zip(each) {
            if let Some(slot) = list.get_mut(count) {
                *slot = part;
            }
        }
        count += 1;
    }
    let Some(images) = super::image::specified(images.get(..count).unwrap_or(&[]), sheet, memory)?
    else {
        return Ok(None);
    };
    let mut out = td_alloc::BudgetVec::with_capacity(memory, 7)?;
    out.try_push((
        Property::BackgroundColor,
        color.unwrap_or(Specified::Initial),
    ))?;
    out.try_push((Property::BackgroundImage, images))?;
    let longhands = [
        Property::BackgroundPosition,
        Property::BackgroundSize,
        Property::BackgroundRepeat,
        Property::BackgroundOrigin,
        Property::BackgroundClip,
    ];
    for (property, list) in longhands.into_iter().zip(&places) {
        let parts = list.get(..count).unwrap_or(&[]);
        let Some(value) = super::background::specified(property, parts, true, memory)? else {
            return Ok(None);
        };
        out.try_push((property, value))?;
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;
    use crate::conditions::supports_matches;
    use crate::test_tree::{tree, Handle};
    use crate::values::{ComputedStyle, Property};
    use crate::{Origin, StyleSet};

    /// CSS Color 4 §6.1's table (CRD 2026-11-12), name and decimal columns,
    /// transcribed from the specification's markup rather than from `NAMED`.
    const SPEC_NAMED: &[(&str, u8, u8, u8)] = &[
        ("aliceblue", 240, 248, 255),
        ("antiquewhite", 250, 235, 215),
        ("aqua", 0, 255, 255),
        ("aquamarine", 127, 255, 212),
        ("azure", 240, 255, 255),
        ("beige", 245, 245, 220),
        ("bisque", 255, 228, 196),
        ("black", 0, 0, 0),
        ("blanchedalmond", 255, 235, 205),
        ("blue", 0, 0, 255),
        ("blueviolet", 138, 43, 226),
        ("brown", 165, 42, 42),
        ("burlywood", 222, 184, 135),
        ("cadetblue", 95, 158, 160),
        ("chartreuse", 127, 255, 0),
        ("chocolate", 210, 105, 30),
        ("coral", 255, 127, 80),
        ("cornflowerblue", 100, 149, 237),
        ("cornsilk", 255, 248, 220),
        ("crimson", 220, 20, 60),
        ("cyan", 0, 255, 255),
        ("darkblue", 0, 0, 139),
        ("darkcyan", 0, 139, 139),
        ("darkgoldenrod", 184, 134, 11),
        ("darkgray", 169, 169, 169),
        ("darkgreen", 0, 100, 0),
        ("darkgrey", 169, 169, 169),
        ("darkkhaki", 189, 183, 107),
        ("darkmagenta", 139, 0, 139),
        ("darkolivegreen", 85, 107, 47),
        ("darkorange", 255, 140, 0),
        ("darkorchid", 153, 50, 204),
        ("darkred", 139, 0, 0),
        ("darksalmon", 233, 150, 122),
        ("darkseagreen", 143, 188, 143),
        ("darkslateblue", 72, 61, 139),
        ("darkslategray", 47, 79, 79),
        ("darkslategrey", 47, 79, 79),
        ("darkturquoise", 0, 206, 209),
        ("darkviolet", 148, 0, 211),
        ("deeppink", 255, 20, 147),
        ("deepskyblue", 0, 191, 255),
        ("dimgray", 105, 105, 105),
        ("dimgrey", 105, 105, 105),
        ("dodgerblue", 30, 144, 255),
        ("firebrick", 178, 34, 34),
        ("floralwhite", 255, 250, 240),
        ("forestgreen", 34, 139, 34),
        ("fuchsia", 255, 0, 255),
        ("gainsboro", 220, 220, 220),
        ("ghostwhite", 248, 248, 255),
        ("gold", 255, 215, 0),
        ("goldenrod", 218, 165, 32),
        ("gray", 128, 128, 128),
        ("green", 0, 128, 0),
        ("greenyellow", 173, 255, 47),
        ("grey", 128, 128, 128),
        ("honeydew", 240, 255, 240),
        ("hotpink", 255, 105, 180),
        ("indianred", 205, 92, 92),
        ("indigo", 75, 0, 130),
        ("ivory", 255, 255, 240),
        ("khaki", 240, 230, 140),
        ("lavender", 230, 230, 250),
        ("lavenderblush", 255, 240, 245),
        ("lawngreen", 124, 252, 0),
        ("lemonchiffon", 255, 250, 205),
        ("lightblue", 173, 216, 230),
        ("lightcoral", 240, 128, 128),
        ("lightcyan", 224, 255, 255),
        ("lightgoldenrodyellow", 250, 250, 210),
        ("lightgray", 211, 211, 211),
        ("lightgreen", 144, 238, 144),
        ("lightgrey", 211, 211, 211),
        ("lightpink", 255, 182, 193),
        ("lightsalmon", 255, 160, 122),
        ("lightseagreen", 32, 178, 170),
        ("lightskyblue", 135, 206, 250),
        ("lightslategray", 119, 136, 153),
        ("lightslategrey", 119, 136, 153),
        ("lightsteelblue", 176, 196, 222),
        ("lightyellow", 255, 255, 224),
        ("lime", 0, 255, 0),
        ("limegreen", 50, 205, 50),
        ("linen", 250, 240, 230),
        ("magenta", 255, 0, 255),
        ("maroon", 128, 0, 0),
        ("mediumaquamarine", 102, 205, 170),
        ("mediumblue", 0, 0, 205),
        ("mediumorchid", 186, 85, 211),
        ("mediumpurple", 147, 112, 219),
        ("mediumseagreen", 60, 179, 113),
        ("mediumslateblue", 123, 104, 238),
        ("mediumspringgreen", 0, 250, 154),
        ("mediumturquoise", 72, 209, 204),
        ("mediumvioletred", 199, 21, 133),
        ("midnightblue", 25, 25, 112),
        ("mintcream", 245, 255, 250),
        ("mistyrose", 255, 228, 225),
        ("moccasin", 255, 228, 181),
        ("navajowhite", 255, 222, 173),
        ("navy", 0, 0, 128),
        ("oldlace", 253, 245, 230),
        ("olive", 128, 128, 0),
        ("olivedrab", 107, 142, 35),
        ("orange", 255, 165, 0),
        ("orangered", 255, 69, 0),
        ("orchid", 218, 112, 214),
        ("palegoldenrod", 238, 232, 170),
        ("palegreen", 152, 251, 152),
        ("paleturquoise", 175, 238, 238),
        ("palevioletred", 219, 112, 147),
        ("papayawhip", 255, 239, 213),
        ("peachpuff", 255, 218, 185),
        ("peru", 205, 133, 63),
        ("pink", 255, 192, 203),
        ("plum", 221, 160, 221),
        ("powderblue", 176, 224, 230),
        ("purple", 128, 0, 128),
        ("rebeccapurple", 102, 51, 153),
        ("red", 255, 0, 0),
        ("rosybrown", 188, 143, 143),
        ("royalblue", 65, 105, 225),
        ("saddlebrown", 139, 69, 19),
        ("salmon", 250, 128, 114),
        ("sandybrown", 244, 164, 96),
        ("seagreen", 46, 139, 87),
        ("seashell", 255, 245, 238),
        ("sienna", 160, 82, 45),
        ("silver", 192, 192, 192),
        ("skyblue", 135, 206, 235),
        ("slateblue", 106, 90, 205),
        ("slategray", 112, 128, 144),
        ("slategrey", 112, 128, 144),
        ("snow", 255, 250, 250),
        ("springgreen", 0, 255, 127),
        ("steelblue", 70, 130, 180),
        ("tan", 210, 180, 140),
        ("teal", 0, 128, 128),
        ("thistle", 216, 191, 216),
        ("tomato", 255, 99, 71),
        ("turquoise", 64, 224, 208),
        ("violet", 238, 130, 238),
        ("wheat", 245, 222, 179),
        ("white", 255, 255, 255),
        ("whitesmoke", 245, 245, 245),
        ("yellow", 255, 255, 0),
        ("yellowgreen", 154, 205, 50),
    ];

    fn rgba(red: u8, green: u8, blue: u8, alpha: u8) -> Color {
        Color {
            red,
            green,
            blue,
            alpha,
        }
    }

    fn style(css: &str, inline: &str, parent: Option<&ComputedStyle>) -> ComputedStyle {
        let nodes = tree();
        let initial = ComputedStyle::new(&crate::memory().unwrap()).unwrap();
        StyleSet::new(&[(Origin::Author, css)])
            .unwrap()
            .compute(
                &Handle {
                    nodes: &nodes,
                    index: 3,
                },
                Some(parent.unwrap_or(&initial)),
                16.0,
                inline,
            )
            .unwrap()
    }

    fn get(style: &ComputedStyle, property: Property) -> Color {
        match style.get(property) {
            Some(ComputedValue::Color(color)) => *color,
            other => panic!("{property:?} is {other:?}"),
        }
    }

    // An earlier valid declaration that an invalid one must not erase.
    const KEPT: Color = Color {
        red: 1,
        green: 2,
        blue: 3,
        alpha: 4,
    };

    /// `color` after `color:#01020304; color:VALUE`: KEPT when VALUE is invalid.
    fn color(value: &str) -> Color {
        get(
            &style("", &format!("color:#01020304;color:{value}"), None),
            Property::Color,
        )
    }

    /// `background-color` after a KEPT background-color and `background:VALUE`.
    fn background(value: &str) -> Color {
        get(
            &style(
                "",
                &format!("background-color:#01020304;background:{value}"),
                None,
            ),
            Property::BackgroundColor,
        )
    }

    #[test]
    fn every_named_color_matches_the_specification_table() {
        assert_eq!(NAMED.len(), 148);
        assert_eq!(SPEC_NAMED.len(), NAMED.len());
        assert!(
            NAMED.windows(2).all(|w| w[0].0 < w[1].0),
            "binary search order"
        );
        assert!(NAMED.iter().all(|(name, _)| name.len() <= LONGEST_NAME));
        for (name, red, green, blue) in SPEC_NAMED {
            let want = rgba(*red, *green, *blue, 255);
            assert_eq!(color(name), want, "{name}");
            assert_eq!(color(&name.to_ascii_uppercase()), want, "{name}");
        }
    }

    #[test]
    fn named_colors_spot_checks_and_case() {
        // CSS Color 4 §6.1: rebeccapurple is #663399; grey spellings alias gray.
        assert_eq!(color("rebeccapurple"), rgba(102, 51, 153, 255));
        assert_eq!(color("RebeccaPurple"), rgba(102, 51, 153, 255));
        assert_eq!(color("lightGoldenRodYellow"), rgba(250, 250, 210, 255));
        assert_eq!(color("darkslategrey"), color("darkslategray"));
        assert_eq!(color("green"), rgba(0, 128, 0, 255));
        assert_eq!(color("lime"), rgba(0, 255, 0, 255));
        for unknown in [
            "notacolor",
            "lightgoldenrodyellowx",
            "greyish",
            "\"red\"",
            "a",
        ] {
            assert_eq!(color(unknown), KEPT, "{unknown}");
        }
    }

    #[test]
    fn modern_oklab_and_oklch() {
        for (input, expected) in [
            ("oklab(62.7955% 0.22486 0.12585)", rgba(255, 0, 0, 255)),
            (
                "OKLCH(62.7955% 0.25768 29.234deg / 25%)",
                rgba(255, 0, 0, 64),
            ),
            ("oklab(50% none 0 / 0.5)", rgba(99, 99, 99, 128)),
            ("oklch(0.5 -0.2 0.4turn)", rgba(99, 99, 99, 255)),
            ("oklch(105% 0.3 120)", rgba(255, 255, 255, 255)),
            ("oklab(-1 0.2 0)", rgba(0, 0, 0, 255)),
            ("oklab(calc(25% + 25%) 0 0 / none)", rgba(99, 99, 99, 0)),
        ] {
            assert_eq!(color(input), expected, "{input}");
        }
        assert_eq!(color("oklab(.5 25% -25%)"), color("oklab(50% .1 -.1)"));
        assert_eq!(color("oklch(.5 25% -.25turn)"), color("oklch(50% .1 270)"));
        assert_eq!(background("oklch(50% none none)"), rgba(99, 99, 99, 255));
    }

    #[test]
    fn modern_system_colors_use_one_palette_independent_of_history() {
        for name in [
            "AccentColor",
            "AccentColorText",
            "ActiveText",
            "ButtonBorder",
            "ButtonFace",
            "ButtonText",
            "Canvas",
            "CanvasText",
            "Field",
            "FieldText",
            "GrayText",
            "Highlight",
            "HighlightText",
            "LinkText",
            "Mark",
            "MarkText",
            "SelectedItem",
            "SelectedItemText",
            "VisitedText",
        ] {
            assert_ne!(color(name), KEPT, "{name}");
            assert_eq!(color(name).alpha, 255);
        }
        assert_eq!(color("CANVAS"), color("white"));
        assert_eq!(color("CanvasText"), color("black"));
        assert_eq!(color("VisitedText"), color("LinkText"));
        assert_ne!(color("ButtonFace"), color("ButtonText"));
        assert!(supports_matches("(border:1px solid ButtonBorder)").unwrap());
    }

    #[test]
    fn modern_mixing_spaces_and_weights() {
        for (input, expected) in [
            ("color-mix(in srgb,red,blue)", rgba(128, 0, 128, 255)),
            ("color-mix(IN SRGB, 25% red, blue)", rgba(64, 0, 191, 255)),
            (
                "color-mix(in srgb,red 20%,blue 20%)",
                rgba(128, 0, 128, 102),
            ),
            (
                "color-mix(in srgb,red 80%,blue 80%)",
                rgba(128, 0, 128, 255),
            ),
            ("color-mix(in srgb,red,transparent)", rgba(255, 0, 0, 128)),
            ("color-mix(in srgb, red, lime, blue)", rgba(85, 85, 85, 255)),
            ("color-mix(in srgb-linear,red,blue)", rgba(188, 0, 188, 255)),
            ("color-mix(in oklab,red,blue)", rgba(140, 83, 162, 255)),
            ("color-mix(black,white)", rgba(99, 99, 99, 255)),
            ("color-mix(in oklch, red, blue)", rgba(186, 0, 194, 255)),
            (
                "color-mix(in srgb,color-mix(in srgb,red,blue),white)",
                rgba(191, 128, 191, 255),
            ),
        ] {
            assert_eq!(color(input), expected, "{input}");
        }
        assert_eq!(
            color("color-mix(in oklch,oklch(50% 0.1 350),oklch(50% 0.1 10))"),
            color("oklch(50% 0.1 0)")
        );
        assert_eq!(
            color("color-mix(in oklch longer hue,oklch(50% 0.1 350),oklch(50% 0.1 10))"),
            color("oklch(50% 0.1 180)")
        );
    }

    #[test]
    fn modern_currentcolor_uses_the_element_at_compute_time() {
        let parent = style("", "color:red", None);
        let child = style(
            "",
            "color:color-mix(in srgb,currentColor,blue);\
           --bg:color-mix(in srgb, currentColor 10%, transparent);\
           background:var(--bg);border:solid color-mix(in srgb,currentColor,white);\
           box-shadow:1px 2px color-mix(in srgb,currentColor,transparent)",
            Some(&parent),
        );
        assert_eq!(child.color(), rgba(128, 0, 128, 255));
        assert_eq!(
            get(&child, Property::BackgroundColor),
            rgba(128, 0, 128, 26)
        );
        assert_eq!(
            get(&child, Property::BorderLeftColor),
            rgba(192, 128, 192, 255)
        );
        let Some(ComputedValue::Shadows(list)) = child.get(Property::BoxShadow) else {
            panic!("missing shadow");
        };
        assert_eq!(list[0].color, rgba(128, 0, 128, 128));
    }

    #[test]
    fn modern_mixes_charge_deferred_work_and_reach_gradients() {
        let nodes = tree();
        let e = Handle {
            nodes: &nodes,
            index: 3,
        };
        let work = |declaration: &str| {
            let mut stats = crate::ComputeStats::default();
            let sheet = format!("* {{{declaration}}}");
            let set = StyleSet::new(&[(Origin::Author, &sheet)]).unwrap();
            set.compute_with_stats(&e, None, 16.0, "", &mut stats)
                .unwrap();
            stats.grid_items
        };
        assert_eq!(work("color:color-mix(in srgb,red,blue)"), 0);
        assert!(work("color:color-mix(in srgb,currentcolor,blue)") > 0);
        assert!(work("box-shadow:1px 1px color-mix(in srgb,currentcolor,blue)") > 0);
        let styled = style(
            "* {color:red; background-image:linear-gradient(\
            color-mix(in srgb,currentcolor,blue),white)}",
            "",
            None,
        );
        let Some(ComputedValue::Images(images)) = styled.get(Property::BackgroundImage) else {
            panic!("missing gradient");
        };
        assert_eq!(
            images.stops(&images.layers()[0])[0].color,
            Some(rgba(128, 0, 128, 255))
        );
    }

    #[test]
    fn modern_invalid_values_keep_the_previous_declaration() {
        for input in [
            "oklab(50%, 0, 0)",
            "oklch(50% 0.2 10%)",
            "oklab(.5 0 10deg)",
            "oklch(50% 0 0 / 1rad)",
            "color-mix(in srgb,red 0%,blue 0%)",
            "color-mix(in srgb,red -20%,blue)",
            "color-mix(in srgb,red 120%,blue)",
            "color-mix(in srgb,red 50% blue)",
            "color-mix(in srgb,red,)",
            "color-mix(in srgb longer hue,red,blue)",
            "color-mix(in unknown,red,blue)",
        ] {
            assert_eq!(color(input), KEPT, "{input}");
        }
    }

    #[test]
    fn modern_mix_depth_and_count_reset_for_each_color() {
        let mut mixed = String::from("red");
        for _ in 0..8 {
            mixed = format!("color-mix(in srgb,{mixed},red)");
        }
        assert_eq!(color(&mixed), color("red"));
        let too_deep = format!("p {{color:color-mix(in srgb,{mixed},red)}}");
        assert!(matches!(
            StyleSet::new(&[(Origin::Author, &too_deep)]),
            Err(Error::Limit("MAX_COLOR_DEPTH"))
        ));
        let terms = "red,".repeat(62);
        let wide = format!("color-mix(in srgb,{terms}red)");
        assert_eq!(color(&wide), color("red"));
        let several = format!("p {{color:{wide}; background:{wide}; border-color:{wide}}}");
        assert!(StyleSet::new(&[(Origin::Author, &several)]).is_ok());
        let too_wide = format!("p {{color:color-mix(in srgb,{terms}red,red)}}");
        assert!(matches!(
            StyleSet::new(&[(Origin::Author, &too_wide)]),
            Err(Error::Limit("MAX_COLOR_PARTS"))
        ));
        let valid = crate::Sheet::new(Origin::Author, &several);
        let invalid = crate::Sheet::new(Origin::Author, &too_wide);
        let (_, refused) = StyleSet::from_sheets(
            &[valid, invalid, valid],
            &crate::conditions::Environment::default(),
            &crate::memory().unwrap(),
        )
        .unwrap();
        assert_eq!(refused.len(), 1);
        let refusal = refused.iter().next().unwrap();
        assert_eq!(
            (refusal.index, refusal.error),
            (1, Error::Limit("MAX_COLOR_PARTS"))
        );

        // A right-deep mix holds every preceding left side on the stack.
        let mut live = String::from("currentcolor");
        for _ in 0..8 {
            live = format!("color-mix(in srgb,red,{live})");
        }
        let styled = style("", &format!("color:red;background:{live}"), None);
        assert_eq!(get(&styled, Property::BackgroundColor), color("red"));
    }

    #[test]
    fn transparent_and_currentcolor() {
        assert_eq!(color("transparent"), Color::TRANSPARENT);
        assert_eq!(color("TRANSPARENT"), Color::TRANSPARENT);
        let parent = style("", "color:rgb(0 0 255)", None);
        let child = style(
            "",
            "color:currentColor;background-color:currentcolor;border-top-color:currentcolor",
            Some(&parent),
        );
        // color: currentcolor is color: inherit (CSS Color 4 §6.4).
        assert_eq!(child.color(), rgba(0, 0, 255, 255));
        assert_eq!(get(&child, Property::BackgroundColor), rgba(0, 0, 255, 255));
        let own = style(
            "",
            "color:hsl(0 100% 50% / 50%);background:currentcolor",
            None,
        );
        assert_eq!(get(&own, Property::BackgroundColor), rgba(255, 0, 0, 128));
    }

    #[test]
    fn rgb_functions_in_legacy_and_modern_syntax() {
        for (input, want) in [
            ("rgb(255, 0, 0)", rgba(255, 0, 0, 255)),
            ("rgb(255,0,0)", rgba(255, 0, 0, 255)),
            ("RGBA(255 , 0 , 0 , 0.5)", rgba(255, 0, 0, 128)),
            ("rgba(1, 2, 3)", rgba(1, 2, 3, 255)),
            ("rgb(1, 2, 3, 40%)", rgba(1, 2, 3, 102)),
            ("rgb(100%, 50%, 0%)", rgba(255, 128, 0, 255)),
            ("rgba(0%, 0%, 100%, 1)", rgba(0, 0, 255, 255)),
            ("rgb(1 2 3)", rgba(1, 2, 3, 255)),
            ("rgb(1 2 3 / 50%)", rgba(1, 2, 3, 128)),
            ("rgb(1 2 3/.25)", rgba(1, 2, 3, 64)),
            ("rgba(1 2 3)", rgba(1, 2, 3, 255)),
            // Modern syntax mixes numbers and percentages, and none is zero.
            ("rgb(10% 20 none)", rgba(26, 20, 0, 255)),
            ("rgb(none none none / none)", Color::TRANSPARENT),
            ("rgb(1 2 3 / none)", rgba(1, 2, 3, 0)),
            // Rounding is to the nearest integer, halves toward +∞.
            ("rgb(0.5 1.49 254.5)", rgba(1, 1, 255, 255)),
            ("rgb(0.49 0 0 / 0.5)", rgba(0, 0, 0, 128)),
            ("rgb(0 0 0 / 0.501961)", rgba(0, 0, 0, 128)),
            // Out-of-range channels and alpha clamp (§5.1, §4.2).
            ("rgb(300 -20 127.5)", rgba(255, 0, 128, 255)),
            ("rgb(150%, -5%, 0%)", rgba(255, 0, 0, 255)),
            ("rgb(1 2 3 / 2)", rgba(1, 2, 3, 255)),
            ("rgb(1 2 3 / -1)", rgba(1, 2, 3, 0)),
            ("rgb(1 2 3 / 150%)", rgba(1, 2, 3, 255)),
            ("rgb(1e300 0 0)", rgba(255, 0, 0, 255)),
            // calc() resolving to a number or a percentage.
            (
                "rgb(calc(100 + 155) 0 calc(50% * 2))",
                rgba(255, 0, 255, 255),
            ),
            ("rgba(0, 0, 0, calc(1 / 2))", rgba(0, 0, 0, 128)),
            ("rgb(calc(50%), 0%, 0%)", rgba(128, 0, 0, 255)),
            ("rgb(calc(1000) 0 0 / calc(-1))", rgba(255, 0, 0, 0)),
        ] {
            assert_eq!(color(input), want, "{input}");
        }
    }

    #[test]
    fn hsl_functions_hues_and_clamping() {
        for (input, want) in [
            ("hsl(0, 100%, 50%)", rgba(255, 0, 0, 255)),
            ("hsla(120, 100%, 50%, 0.25)", rgba(0, 255, 0, 64)),
            ("hsl(120deg 100% 25%)", rgba(0, 128, 0, 255)),
            ("HSL(240 100 50)", rgba(0, 0, 255, 255)),
            ("hsl(240 100% 50 / 50%)", rgba(0, 0, 255, 128)),
            ("hsla(240 100% 50%)", rgba(0, 0, 255, 255)),
            // Hue units: deg, grad, rad and turn; numbers are degrees.
            ("hsl(0.5turn 100% 50%)", rgba(0, 255, 255, 255)),
            ("hsl(200grad 100% 50%)", rgba(0, 255, 255, 255)),
            ("hsl(3.141592653589793rad 100% 50%)", rgba(0, 255, 255, 255)),
            ("hsl(180DEG, 100%, 50%)", rgba(0, 255, 255, 255)),
            // Normalized into [0, 360).
            ("hsl(-120deg 100% 50%)", rgba(0, 0, 255, 255)),
            ("hsl(480 100% 50%)", rgba(0, 255, 0, 255)),
            ("hsl(-540 100% 50%)", rgba(0, 255, 255, 255)),
            ("hsl(1e300deg 0% 50%)", rgba(128, 128, 128, 255)),
            ("hsl(1e300turn 0% 50%)", rgba(128, 128, 128, 255)),
            ("hsl(1e300rad 100% 0%)", rgba(0, 0, 0, 255)),
            // none is zero in modern syntax.
            ("hsl(none 0% 100% / none)", rgba(255, 255, 255, 0)),
            ("hsl(none 100% 50%)", rgba(255, 0, 0, 255)),
            // Negative saturation clamps to 0% (§7); out-of-gamut channels clamp.
            ("hsl(0 -50% 40%)", rgba(102, 102, 102, 255)),
            ("hsl(0 100% 150%)", rgba(255, 255, 255, 255)),
            ("hsl(0 100% -20%)", rgba(0, 0, 0, 255)),
            ("hsl(0 1e300% 50%)", rgba(255, 0, 0, 255)),
            ("hsl(0 100% 50% / 2)", rgba(255, 0, 0, 255)),
            (
                "hsl(calc(60 * 2) calc(50% + 50%) 25%)",
                rgba(0, 128, 0, 255),
            ),
        ] {
            assert_eq!(color(input), want, "{input}");
        }
    }

    #[test]
    fn invalid_color_functions_keep_the_cascaded_value() {
        for invalid in [
            // Legacy syntax: no mixing, no none, commas throughout.
            "rgb(1, 2%, 3)",
            "rgb(1%, 2, 3%)",
            "rgb(1, 2, none)",
            "rgba(1, 2, 3, none)",
            "rgb(1,2 3)",
            "rgb(1 2 3, 0.5)",
            "rgb(1, 2, 3 / 0.5)",
            "rgb(1,2,3,)",
            "rgb(,1,2,3)",
            "rgb(1,,2,3)",
            "hsl(0, 100, 50%)",
            "hsl(0, 100%, 50)",
            "hsl(none, 100%, 50%)",
            "hsl(0, 100%, 50%, none)",
            // Missing and extra arguments.
            "rgb()",
            "rgb(1 2)",
            "rgb(1, 2)",
            "rgb(1 2 3 4)",
            "rgb(1, 2, 3, 4, 5)",
            "rgb(1 2 3 /)",
            "rgb(1 2 3 / 0.5 / 1)",
            "rgb(1 2 / 3)",
            "rgb(/ 1 2 3)",
            "hsl(0deg, 50%)",
            // Wrong types.
            "rgb(10deg 0 0)",
            "rgb(1px 0 0)",
            "rgb(1 2 3 / 1deg)",
            "hsl(10px 50% 50%)",
            "hsl(0 50deg 50%)",
            "rgb(red 0 0)",
            "rgb(\"1\" 0 0)",
            "rgb(1e999 0 0)",
            // calc() only as a number or percentage; never a length or angle.
            "rgb(calc(10px) 0 0)",
            "rgb(calc(10% + 1px) 0 0)",
            "rgb(calc(10% + 0px) 0 0)",
            "rgb(calc(1 + 10%) 0 0)",
            "hsl(calc(10deg) 50% 50%)",
            "rgb(min(1, 2) 0 0)",
            // Unimplemented colour functions and syntaxes.
            "hwb(0 0% 0%)",
            "lab(50% 0 0)",
            "color(srgb 1 0 0)",
            "rgb(from red r g b)",
            "rgb(1 2 3) red",
            "-webkit-rgb(1 2 3)",
        ] {
            assert_eq!(color(invalid), KEPT, "{invalid}");
        }
    }

    #[test]
    fn background_shorthand_sets_the_final_layer_color() {
        for (input, want) in [
            ("#fff", rgba(255, 255, 255, 255)),
            ("rgb(0 0 255 / 50%)", rgba(0, 0, 255, 128)),
            (
                "url(x) no-repeat center / cover #fff",
                rgba(255, 255, 255, 255),
            ),
            ("url(\"x.png\") red", rgba(255, 0, 0, 255)),
            ("red url(x)", rgba(255, 0, 0, 255)),
            (
                "url(a.png), src(\"b.png\") 0 0 / 10px auto, hsl(240 100% 50%)",
                rgba(0, 0, 255, 255),
            ),
            (
                "url(a.png) repeat-y, navy url(b.png) fixed",
                rgba(0, 0, 128, 255),
            ),
            (
                "url(x) 0 0 / 50% repeat-y scroll padding-box content-box red",
                rgba(255, 0, 0, 255),
            ),
            // CSS Backgrounds 3 §2.10's example.
            (
                "url(\"chess.png\") 40% / 10em gray round fixed border-box",
                rgba(128, 128, 128, 255),
            ),
            ("currentcolor", Color::BLACK),
            ("transparent", Color::TRANSPARENT),
            // A shorthand without a colour resets background-color.
            ("none", Color::TRANSPARENT),
            ("url(x)", Color::TRANSPARENT),
            ("url(x), url(y) no-repeat", Color::TRANSPARENT),
            ("0 0", Color::TRANSPARENT),
            ("left top", Color::TRANSPARENT),
            ("top left", Color::TRANSPARENT),
            ("center", Color::TRANSPARENT),
            ("10px top", Color::TRANSPARENT),
            ("right 10px bottom 20px", Color::TRANSPARENT),
            ("left 10px top", Color::TRANSPARENT),
            ("center bottom 5%", Color::TRANSPARENT),
            ("calc(10% + 2px) 0 / calc(5px * 2)", Color::TRANSPARENT),
            ("center / contain", Color::TRANSPARENT),
            ("repeat no-repeat", Color::TRANSPARENT),
            ("border-box padding-box", Color::TRANSPARENT),
            // A url layer keeps its colour.
            (
                "#333 url(hero.jpg) center/cover no-repeat",
                rgba(0x33, 0x33, 0x33, 255),
            ),
            // Skipped slots take any CSS Values 4 length unit, percentages
            // and calc()/min()/max()/clamp() stepped over whole.
            (
                "#333 url(hero.jpg) center / 100vw auto",
                rgba(0x33, 0x33, 0x33, 255),
            ),
            ("url(x) 0 1vh red", rgba(255, 0, 0, 255)),
            ("red url(x) 1ch 1ex", rgba(255, 0, 0, 255)),
            ("min(1px, 2px) red", rgba(255, 0, 0, 255)),
            ("clamp(1px, 2vw, 3px) 0 red", rgba(255, 0, 0, 255)),
            ("MAX(1em, 10%) 0 / CALC(1px) auto red", rgba(255, 0, 0, 255)),
            ("1DVH 2cqmin / 3rlh 4svmax red", rgba(255, 0, 0, 255)),
            ("left 1lh top 2ic / 1cap red", rgba(255, 0, 0, 255)),
            ("-5vw -1% red", rgba(255, 0, 0, 255)),
            ("initial", Color::TRANSPARENT),
            ("unset", Color::TRANSPARENT),
        ] {
            assert_eq!(background(input), want, "{input}");
        }
    }

    #[test]
    fn invalid_background_shorthands_keep_the_cascaded_value() {
        for invalid in [
            // A colour only in the final layer, at most once.
            "red, url(x)",
            "url(x) red, url(y)",
            "red blue",
            "red,",
            ", red",
            "",
            // Each component at most once.
            "url(x) url(y)",
            "none none",
            "none url(x)",
            "0 0 left",
            "no-repeat repeat-x",
            "repeat no-repeat repeat",
            "fixed scroll",
            "border-box padding-box content-box",
            // <bg-position> and <bg-size> grammar.
            "left right",
            "top bottom",
            "top 10px",
            "0 0 0 0 0",
            "center 10px top",
            "left 10px right 5px",
            "/ cover",
            "0 0 /",
            "0 0 / -5px",
            "0 0 / cover contain",
            "0 0 / red",
            "auto",
            "0 0 / -1vw red",
            "0 0 / -1% red",
            // Units and functions outside the length subset.
            "1deg 0 red",
            "1s red",
            "1x red",
            "1foo red",
            "1e999px red",
            "abs(1px) red",
            "env(safe-area-inset-top) red",
            "0 0 / attr(x) red",
            // Gradients td-page does not paint, invalid gradients and
            // image-set() are invalid.
            "linear-gradient(red) red",
            "linear-gradient(red, 10%, 20%, blue) red",
            "radial-gradient(circle 10%, red, blue) red",
            "linear-gradient(red, blue) red, url(x)",
            "conic-gradient(garbage) red",
            "-webkit-linear-gradient(top, red, blue) red",
            "-webkit-gradient(linear, left top, left bottom, from(red), to(blue)) red",
            "image-set(url(x) 1x) red",
            // Anything else.
            "url(x) frobnicate",
            "url(x) 5",
            "element(#x)",
            "cross-fade(url(a), url(b))",
            "red inherit",
            "inherit red",
            "rgb(1, 2%, 3)",
        ] {
            assert_eq!(background(invalid), KEPT, "{invalid:?}");
        }
    }

    #[test]
    fn background_sets_its_longhands_and_fetches_nothing() {
        // td-css has no fetch path: a url() is kept as written, and the
        // shorthand changes exactly what its longhands would.
        assert_eq!(
            style(
                "",
                "background:url(https://example.invalid/x.png) #fff",
                None
            ),
            style(
                "",
                "background-color:#fff;background-image:url(https://example.invalid/x.png)",
                None
            )
        );
        assert_eq!(
            style(
                "",
                "background-color:red;background-repeat:space;background:url(x)",
                None
            ),
            style("", "background-image:url(x)", None)
        );
        let parent = style("", "background-color:red", None);
        let child = style(
            "",
            "background-color:blue;background:inherit",
            Some(&parent),
        );
        assert_eq!(get(&child, Property::BackgroundColor), rgba(255, 0, 0, 255));
        let important = style("p{background:red!important}", "background:blue", None);
        assert_eq!(
            get(&important, Property::BackgroundColor),
            rgba(255, 0, 0, 255)
        );
        let border = style("", "border:1px solid rgb(0 0 255 / 50%)", None);
        assert_eq!(
            get(&border, Property::BorderLeftColor),
            rgba(0, 0, 255, 128)
        );
    }

    #[test]
    fn a_gradient_replaces_the_fallback_and_an_unsupported_one_keeps_it() {
        // The usual fallback pattern: a gradient td-page paints replaces
        // the colour before it, the shorthand resetting the colour to
        // transparent; one it does not paint is an invalid declaration, so
        // the colour before it survives.
        let gradient = style(
            "p{background:#1e5799;background:linear-gradient(to bottom,#1e5799 0%,#7db9e8 100%)}",
            "",
            None,
        );
        assert_eq!(get(&gradient, Property::BackgroundColor), rgba(0, 0, 0, 0));
        assert!(matches!(
            gradient.get(Property::BackgroundImage),
            Some(ComputedValue::Images(_))
        ));
        let fallback = style(
            "p{background:#1e5799;background:-webkit-linear-gradient(top,#1e5799 0%,#7db9e8 100%)}",
            "",
            None,
        );
        assert_eq!(
            get(&fallback, Property::BackgroundColor),
            rgba(0x1e, 0x57, 0x99, 255)
        );
        assert_eq!(
            fallback.get(Property::BackgroundImage),
            Some(&ComputedValue::Keyword("none"))
        );
        // With its colour in the same declaration, both.
        assert_eq!(
            background("linear-gradient(red, blue) #fff"),
            rgba(255, 255, 255, 255)
        );
        let url = style(
            "p{background:#333 url(hero.jpg) center/cover no-repeat}",
            "",
            None,
        );
        assert_eq!(
            get(&url, Property::BackgroundColor),
            rgba(0x33, 0x33, 0x33, 255)
        );
    }

    #[test]
    fn background_and_color_functions_take_var() {
        let vars = style(
            "",
            "--c:0 0 255;--bg:url(x) rgb(var(--c));color:rgb(var(--c) / 50%);background:var(--bg)",
            None,
        );
        assert_eq!(vars.color(), rgba(0, 0, 255, 128));
        assert_eq!(get(&vars, Property::BackgroundColor), rgba(0, 0, 255, 255));
        // Invalid after substitution: unset, not the earlier declaration.
        let invalid = style(
            "",
            "--c:red;background-color:blue;background:var(--c), url(x)",
            None,
        );
        assert_eq!(get(&invalid, Property::BackgroundColor), Color::TRANSPARENT);
    }

    #[test]
    fn supports_queries_the_color_and_background_grammar() {
        for (query, want) in [
            ("(color: rgb(1 2 3 / 50%))", true),
            ("(color: hsl(120deg 50% 50%))", true),
            ("(color: papayawhip)", true),
            ("(background: url(x) no-repeat red)", true),
            ("(color: rgb(1, 2%, 3))", false),
            ("(background: red, url(x))", false),
            ("(color: hwb(0 0% 0%))", false),
            ("(background: url(x) 1vw 2cqi / clamp(1px, 2px, 3px))", true),
            ("(background: conic-gradient(garbage))", false),
            ("(background: linear-gradient(red, blue))", true),
            (
                "(background-image: radial-gradient(circle at top, red, blue))",
                true,
            ),
            ("(background-image: conic-gradient(red, blue))", false),
            ("(background: image-set(url(x) 1x))", false),
        ] {
            assert_eq!(supports_matches(query).unwrap(), want, "{query}");
        }
    }

    #[test]
    fn hostile_color_values_are_bounded() {
        // calc() nesting inside a colour obeys MAX_CALC_DEPTH.
        let depth = crate::calc::MAX_CALC_DEPTH + 1;
        let deep = format!(
            "p{{color:rgb({}1{} 0 0)}}",
            "calc(".repeat(depth),
            ")".repeat(depth)
        );
        assert_eq!(
            StyleSet::new(&[(Origin::Author, deep.as_str())]).err(),
            Some(Error::Limit("MAX_CALC_DEPTH"))
        );
        let shallow = format!(
            "rgb({}1{} 0 0)",
            "calc(".repeat(depth - 1),
            ")".repeat(depth - 1)
        );
        assert_eq!(color(&shallow), rgba(1, 0, 0, 255));
        // Function nesting past MAX_NESTING is refused by syntax.
        let nested = format!(
            "p{{color:{}1{}}}",
            "rgb(".repeat(crate::MAX_NESTING + 1),
            ")".repeat(crate::MAX_NESTING + 1)
        );
        assert!(matches!(
            StyleSet::new(&[(Origin::Author, nested.as_str())]),
            Err(Error::Limit(_))
        ));
        let rgb_nest = format!("{}1{}", "rgb(".repeat(20), ")".repeat(20));
        assert_eq!(color(&rgb_nest), KEPT);
        // Huge argument lists are invalid, inspected only up to their eighth
        // component.
        let arguments = format!("rgb({}1)", "1,".repeat(40_000));
        assert_eq!(color(&arguments), KEPT);
        let calcs = format!("rgb({}calc(1))", "calc(1) ".repeat(20_000));
        assert_eq!(color(&calcs), KEPT);
        // Layers past MAX_LAYERS are invalid, read no further.
        let layers = format!("{}red", "url(x),".repeat(20_000));
        assert_eq!(background(&layers), KEPT);
        let most = format!("{}red", "url(x),".repeat(crate::values::MAX_LAYERS - 1));
        assert_eq!(background(&most), rgba(255, 0, 0, 255));
        let misplaced = format!("{}red,url(x)", "url(x),".repeat(20_000));
        assert_eq!(background(&misplaced), KEPT);
        // Skipped math functions are stepped over whole, without the
        // calc() depth check: their depth is MAX_NESTING's.
        let math = format!(
            "{}1px{} 0 blue",
            "calc(".repeat(crate::calc::MAX_CALC_DEPTH + 4),
            ")".repeat(crate::calc::MAX_CALC_DEPTH + 4)
        );
        assert_eq!(background(&math), rgba(0, 0, 255, 255));
        let image = format!(
            "linear-gradient({}red{}) blue",
            "linear-gradient(".repeat(20),
            ")".repeat(20)
        );
        assert_eq!(background(&image), KEPT);
    }
}
