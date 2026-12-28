use super::*;
use Property::*;
pub(super) const BORDER_STYLES: &[Property] = &[
    BorderTopStyle,
    BorderRightStyle,
    BorderBottomStyle,
    BorderLeftStyle,
];
pub(super) const BORDER_COLORS: &[Property] = &[
    BorderTopColor,
    BorderRightColor,
    BorderBottomColor,
    BorderLeftColor,
];
const BORDER_ALL: &[Property] = &[
    BorderTopWidth,
    BorderRightWidth,
    BorderBottomWidth,
    BorderLeftWidth,
    BorderTopStyle,
    BorderRightStyle,
    BorderBottomStyle,
    BorderLeftStyle,
    BorderTopColor,
    BorderRightColor,
    BorderBottomColor,
    BorderLeftColor,
];
const FONT: &[Property] = &[
    FontStyle,
    FontVariant,
    FontWeight,
    FontSize,
    LineHeight,
    FontFamily,
];
const LIST_STYLE: &[Property] = &[ListStyleType, ListStylePosition];
/// What `background` sets (Backgrounds 3 §2.10): every background
/// longhand td-css computes.
const BACKGROUND: &[Property] = &[
    BackgroundColor,
    BackgroundImage,
    BackgroundPosition,
    BackgroundSize,
    BackgroundRepeat,
    BackgroundOrigin,
    BackgroundClip,
];
/// `list-style-type`'s keywords, for the longhand and the shorthand alike;
/// lower-latin and upper-latin are Counter Styles 3's aliases of the
/// alphas, kept as written and mapped by layout.
const LIST_STYLE_TYPES: &[&str] = &[
    "none",
    "disc",
    "circle",
    "square",
    "decimal",
    "decimal-leading-zero",
    "lower-roman",
    "upper-roman",
    "lower-alpha",
    "upper-alpha",
    "lower-latin",
    "upper-latin",
];
/// CSS Images 4's `<image>` functions; `list-style` drops its image, so
/// only the name is checked.
const IMAGE_FUNCTIONS: &[&str] = &[
    "url",
    "src",
    "image",
    "image-set",
    "cross-fade",
    "element",
    "linear-gradient",
    "radial-gradient",
    "conic-gradient",
    "repeating-linear-gradient",
    "repeating-radial-gradient",
    "repeating-conic-gradient",
];
const LIST_STYLE_POSITIONS: &[&str] = &["outside", "inside"];
const STYLES: &[&str] = &[
    "none", "hidden", "dotted", "dashed", "solid", "double", "groove", "ridge", "inset", "outset",
];
const FLEX_DIRECTIONS: &[&str] = &["row", "row-reverse", "column", "column-reverse"];
const FLEX_WRAPS: &[&str] = &["nowrap", "wrap", "wrap-reverse"];
/// The single-keyword values of each alignment longhand, and those of
/// them a `safe` or `unsafe` may precede.
const JUSTIFY_CONTENT: &[&str] = &[
    "normal",
    "space-between",
    "space-around",
    "space-evenly",
    "stretch",
    "center",
    "start",
    "end",
    "flex-start",
    "flex-end",
    "left",
    "right",
];
const JUSTIFY_POSITIONS: &[&str] = &[
    "center",
    "start",
    "end",
    "flex-start",
    "flex-end",
    "left",
    "right",
];
const ALIGN_CONTENT: &[&str] = &[
    "normal",
    "space-between",
    "space-around",
    "space-evenly",
    "stretch",
    "center",
    "start",
    "end",
    "flex-start",
    "flex-end",
    "baseline",
];
const CONTENT_POSITIONS: &[&str] = &["center", "start", "end", "flex-start", "flex-end"];
const ALIGN_ITEMS: &[&str] = &[
    "normal",
    "stretch",
    "baseline",
    "center",
    "start",
    "end",
    "self-start",
    "self-end",
    "flex-start",
    "flex-end",
];
const ALIGN_SELF: &[&str] = &[
    "auto",
    "normal",
    "stretch",
    "baseline",
    "center",
    "start",
    "end",
    "self-start",
    "self-end",
    "flex-start",
    "flex-end",
];
const SELF_POSITIONS: &[&str] = &[
    "center",
    "start",
    "end",
    "self-start",
    "self-end",
    "flex-start",
    "flex-end",
];
/// `justify-items` and `justify-self` add left and right, and the
/// items `legacy`.
const JUSTIFY_ITEMS: &[&str] = &[
    "normal",
    "stretch",
    "baseline",
    "center",
    "start",
    "end",
    "self-start",
    "self-end",
    "flex-start",
    "flex-end",
    "left",
    "right",
    "legacy",
];
const JUSTIFY_SELF: &[&str] = &[
    "auto",
    "normal",
    "stretch",
    "baseline",
    "center",
    "start",
    "end",
    "self-start",
    "self-end",
    "flex-start",
    "flex-end",
    "left",
    "right",
];
const JUSTIFY_SELF_POSITIONS: &[&str] = &[
    "center",
    "start",
    "end",
    "self-start",
    "self-end",
    "flex-start",
    "flex-end",
    "left",
    "right",
];
const GRID_TEMPLATE: &[Property] = &[GridTemplateRows, GridTemplateColumns, GridTemplateAreas];
const GRID: &[Property] = &[
    GridTemplateRows,
    GridTemplateColumns,
    GridTemplateAreas,
    GridAutoRows,
    GridAutoColumns,
    GridAutoFlow,
];
const GRID_AREA: &[Property] = &[GridRowStart, GridColumnStart, GridRowEnd, GridColumnEnd];
const OVERFLOW: &[&str] = &["visible", "hidden", "clip", "scroll", "auto"];
/// `pointer-events`: CSS UI 4's `auto` and `none`, and SVG's values, kept
/// as written; td-page reads only `none`.
const POINTER_EVENTS: &[&str] = &[
    "auto",
    "none",
    "visiblepainted",
    "visiblefill",
    "visiblestroke",
    "visible",
    "painted",
    "fill",
    "stroke",
    "all",
];
pub(super) fn targets(name: &str) -> Option<&'static [Property]> {
    match name {
        "border-inline" => Some(&[
            BorderLeftWidth,
            BorderRightWidth,
            BorderLeftStyle,
            BorderRightStyle,
            BorderLeftColor,
            BorderRightColor,
        ]),
        "border-block" => Some(&[
            BorderTopWidth,
            BorderBottomWidth,
            BorderTopStyle,
            BorderBottomStyle,
            BorderTopColor,
            BorderBottomColor,
        ]),
        "border" => Some(BORDER_ALL),
        "border-top" | "border-block-start" => {
            Some(&[BorderTopWidth, BorderTopStyle, BorderTopColor])
        }
        "border-right" | "border-inline-end" => {
            Some(&[BorderRightWidth, BorderRightStyle, BorderRightColor])
        }
        "border-bottom" | "border-block-end" => {
            Some(&[BorderBottomWidth, BorderBottomStyle, BorderBottomColor])
        }
        "border-left" | "border-inline-start" => {
            Some(&[BorderLeftWidth, BorderLeftStyle, BorderLeftColor])
        }
        "font" => Some(FONT),
        "overflow" => Some(&[OverflowX, OverflowY]),
        "background" => Some(BACKGROUND),
        "list-style" => Some(LIST_STYLE),
        "flex" => Some(&[FlexGrow, FlexShrink, FlexBasis]),
        "flex-flow" => Some(&[FlexDirection, FlexWrap]),
        "gap" => Some(&[RowGap, ColumnGap]),
        "grid-template" => Some(GRID_TEMPLATE),
        "grid" => Some(GRID),
        "grid-row" => Some(&[GridRowStart, GridRowEnd]),
        "grid-column" => Some(&[GridColumnStart, GridColumnEnd]),
        "grid-area" => Some(GRID_AREA),
        "place-content" => Some(&[AlignContent, JustifyContent]),
        "place-items" => Some(&[AlignItems, JustifyItems]),
        "place-self" => Some(&[AlignSelf, JustifySelf]),
        "border-radius" => Some(super::decoration::CORNERS),
        _ => None,
    }
}
pub(super) fn extra(p: Property) -> bool {
    matches!(
        p,
        LineHeight
            | FontVariant
            | BorderTopStyle
            | BorderRightStyle
            | BorderBottomStyle
            | BorderLeftStyle
            | VerticalAlign
            | TextIndent
            | TextTransform
            | Visibility
            | OverflowX
            | OverflowY
            | Float
            | Clear
            | Position
            | BoxSizing
            | MinWidth
            | MaxWidth
            | MinHeight
            | MaxHeight
            | LetterSpacing
            | Opacity
            | Top
            | Right
            | Bottom
            | Left
            | ZIndex
            | ListStyleType
            | ListStylePosition
            | BorderCollapse
            | BorderSpacing
            | PointerEvents
            | ColorScheme
            | UserSelect
            | AspectRatio
            | ObjectFit
            | TextOverflow
            | TabSize
            | TextUnderlineOffset
            | TableLayout
            | FlexDirection
            | FlexWrap
            | FlexGrow
            | FlexShrink
            | FlexBasis
            | JustifyContent
            | AlignItems
            | AlignSelf
            | AlignContent
            | RowGap
            | ColumnGap
            | Order
            | GridTemplateColumns
            | GridTemplateRows
            | GridTemplateAreas
            | GridAutoColumns
            | GridAutoRows
            | GridAutoFlow
            | GridRowStart
            | GridRowEnd
            | GridColumnStart
            | GridColumnEnd
            | JustifyItems
            | JustifySelf
            | Content
            | BorderTopLeftRadius
            | BorderTopRightRadius
            | BorderBottomRightRadius
            | BorderBottomLeftRadius
            | BoxShadow
            | BackgroundImage
            | BackgroundPosition
            | BackgroundSize
            | BackgroundRepeat
            | BackgroundOrigin
            | BackgroundClip
    )
}
fn aspect_ratio(input: &[Component]) -> Result<Option<Specified>, Error> {
    if let Some(auto) = keyword(input, &["auto"]) {
        return Ok(Some(auto));
    }
    let mut tokens = input.iter().filter(|v| !v.whitespace()).peekable();
    let auto = |c: &&Component| {
        c.ident()
            .is_some_and(|name| name.eq_ignore_ascii_case("auto"))
    };
    let first = tokens.next_if(auto).is_some();
    let term = |token: Option<&Component>| -> Result<Option<f64>, Error> {
        let value = match token {
            Some(Component::Token(Token::Number(n))) => number(&n.representation),
            Some(c @ Component::Function { .. }) => match calc::scalar(c)? {
                Some(calc::Scalar::Number(n)) => Some(n.max(0.0)),
                _ => None,
            },
            _ => None,
        };
        Ok(value
            .filter(|n| *n >= 0.0)
            .map(|n| n.min(MAX_ABSOLUTE_VALUE)))
    };
    let Some(width) = term(tokens.next())? else {
        return Ok(None);
    };
    let height = if tokens.next_if(|c| c.delim('/')).is_some() {
        let Some(h) = term(tokens.next())? else {
            return Ok(None);
        };
        h
    } else {
        1.0
    };
    let natural = first || tokens.next_if(auto).is_some();
    if tokens.next().is_some() {
        return Ok(None);
    }
    Ok(Some(Specified::Ready(if natural {
        ComputedValue::AutoRatio(width, height)
    } else {
        ComputedValue::Ratio(width, height)
    })))
}

pub(super) fn parse(
    p: Property,
    v: &[Component],
    sheet: Option<u16>,
    memory: &Budget,
) -> Result<Option<Specified>, Error> {
    let result = match p {
        BorderTopStyle | BorderRightStyle | BorderBottomStyle | BorderLeftStyle => {
            keyword(v, STYLES)
        }
        FontVariant => keyword(v, &["normal", "small-caps"]),
        BorderTopLeftRadius
        | BorderTopRightRadius
        | BorderBottomRightRadius
        | BorderBottomLeftRadius => super::decoration::corner(p, v, memory)?,
        BoxShadow => super::decoration::shadows(v, memory)?,
        BackgroundImage => super::image::longhand(v, sheet, memory)?,
        BackgroundPosition | BackgroundSize | BackgroundRepeat | BackgroundOrigin
        | BackgroundClip => super::background::longhand(p, v, memory)?,
        TextTransform => keyword(v, &["none", "capitalize", "uppercase", "lowercase"]),
        Visibility => keyword(v, &["visible", "hidden", "collapse"]),
        OverflowX | OverflowY => keyword(v, OVERFLOW),
        Float | Clear
            if single_ident(v).is_some_and(|s| s.eq_ignore_ascii_case("inline-start")) =>
        {
            Some(Specified::Ready(ComputedValue::Keyword("left")))
        }
        Float | Clear if single_ident(v).is_some_and(|s| s.eq_ignore_ascii_case("inline-end")) => {
            Some(Specified::Ready(ComputedValue::Keyword("right")))
        }
        Float => keyword(v, &["none", "left", "right"]),
        Clear => keyword(v, &["none", "left", "right", "both"]),
        Position => keyword(v, &["static", "relative", "absolute", "fixed", "sticky"]),
        BoxSizing => keyword(v, &["content-box", "border-box"]),
        ListStyleType => keyword(v, LIST_STYLE_TYPES),
        ListStylePosition => keyword(v, LIST_STYLE_POSITIONS),
        BorderCollapse => keyword(v, &["separate", "collapse"]),
        TableLayout => keyword(v, &["auto", "fixed"]),
        BorderSpacing => border_spacing(v, memory)?,
        PointerEvents => keyword(v, POINTER_EVENTS),
        ColorScheme => color_scheme(v),
        TextOverflow => keyword(v, &["clip", "ellipsis"]),
        ObjectFit => keyword(v, &["fill", "contain", "cover", "none", "scale-down"]),
        AspectRatio => aspect_ratio(v)?,
        UserSelect => keyword(v, &["auto", "text", "none", "all"]),
        FlexDirection => keyword(v, FLEX_DIRECTIONS),
        FlexWrap => keyword(v, FLEX_WRAPS),
        FlexGrow | FlexShrink => match v {
            [Component::Token(Token::Number(n))] => number(&n.representation)
                .filter(|n| *n >= 0.0)
                .map(|n| Specified::Ready(ComputedValue::Number(n.min(MAX_ABSOLUTE_VALUE)))),
            _ => None,
        },
        ZIndex => keyword(v, &["auto"]).or_else(|| integer(v)),
        Order => integer(v),
        FlexBasis => keyword(v, &["content"]).or(parse_length(p, v, memory)?),
        JustifyContent | AlignItems | AlignSelf | AlignContent | JustifyItems | JustifySelf => {
            alignment(p, v)
        }
        GridTemplateColumns | GridTemplateRows | GridTemplateAreas | GridAutoColumns
        | GridAutoRows | GridAutoFlow | GridRowStart | GridRowEnd | GridColumnStart
        | GridColumnEnd => super::grid::parse(p, v, memory)?,
        Content => super::content::parse(v, memory)?,
        RowGap | ColumnGap => keyword(v, &["normal"]).or(parse_length(p, v, memory)?),
        LineHeight => {
            if let Some(v) = keyword(v, &["normal"]) {
                Some(v)
            } else if let [Component::Token(Token::Number(n))] = v {
                number(&n.representation)
                    .filter(|n| *n >= 0.0)
                    .map(|n| Specified::Ready(ComputedValue::Number(n.min(MAX_ABSOLUTE_VALUE))))
            } else {
                parse_length(p, v, memory)?
            }
        }
        TabSize => match v {
            [Component::Token(Token::Number(n))] => number(&n.representation)
                .filter(|n| *n >= 0.0)
                .map(|n| Specified::Ready(ComputedValue::Number(n.min(MAX_ABSOLUTE_VALUE)))),
            _ => parse_length(p, v, memory)?,
        },
        TextUnderlineOffset => keyword(v, &["auto"]).or(parse_length(p, v, memory)?),
        Opacity => {
            let n = match v {
                [Component::Token(Token::Number(n))] => number(&n.representation),
                [Component::Token(Token::Percentage(n))] => {
                    number(&n.representation).map(|n| n / 100.0)
                }
                _ => None,
            };
            n.map(|n| Specified::Ready(ComputedValue::Number(n.clamp(0.0, 1.0))))
        }
        VerticalAlign => keyword(
            v,
            &[
                "baseline",
                "sub",
                "super",
                "top",
                "text-top",
                "middle",
                "bottom",
                "text-bottom",
            ],
        )
        .or(parse_length(p, v, memory)?),
        LetterSpacing => keyword(v, &["normal"]).or(parse_length(p, v, memory)?),
        MaxWidth | MaxHeight => keyword(v, &["none"]).or(parse_length(p, v, memory)?),
        _ => parse_length(p, v, memory)?,
    };
    Ok(result)
}
pub(super) fn shorthand(
    name: &str,
    v: &[Component],
    important: bool,
    sheet: Option<u16>,
    memory: &Budget,
) -> Result<BudgetVec<ValueDeclaration>, Error> {
    let mut output = BudgetVec::new(memory)?;
    let Some(targets) = targets(name) else {
        return Ok(output);
    };
    if let Some(global) = global(v) {
        for property in targets {
            output.try_push(ValueDeclaration {
                property: *property,
                value: global.try_clone()?,
                important,
            })?;
        }
        return Ok(output);
    }
    let parsed = match name {
        "background" => color::background(v, sheet, memory)?,
        "font" => font(v, memory)?,
        "overflow" => overflow(v, memory)?,
        "list-style" => list_style(v, memory)?,
        "flex" => flex(v, memory)?,
        "flex-flow" => flex_flow(v, memory)?,
        "gap" => gap(v, memory)?,
        "grid-template" => super::grid::template_shorthand(v, memory)?,
        "grid" => super::grid::grid(v, memory)?,
        "grid-row" | "grid-column" | "grid-area" => super::grid::lines(targets, v, memory)?,
        "place-content" | "place-items" | "place-self" => place(targets, v, memory)?,
        "border-radius" => super::decoration::radius(v, memory)?,
        _ => border(v, targets, memory)?,
    };
    if let Some(parsed) = parsed {
        for (property, value) in parsed {
            output.try_push(ValueDeclaration {
                property,
                value,
                important,
            })?;
        }
    }
    Ok(output)
}

fn color_scheme(v: &[Component]) -> Option<Specified> {
    let mut parts = v
        .iter()
        .filter(|v| !v.whitespace())
        .map(|v| syntax::keyword(v.ident()?, &["only", "normal", "light", "dark"]));
    let mut first = parts.next()??;
    let leading = first == "only";
    if leading {
        first = parts.next()??;
    }
    let mut next = parts.next();
    let key = match (first, next) {
        ("light", Some(Some("dark"))) => {
            next = parts.next();
            "light dark"
        }
        ("dark", Some(Some("light"))) => {
            next = parts.next();
            "dark light"
        }
        ("normal", None) if !leading => first,
        ("light" | "dark", _) => first,
        _ => return None,
    };
    if next.is_some() && (leading || next != Some(Some("only"))) {
        return None;
    }
    parts
        .next()
        .is_none()
        .then_some(Specified::Ready(ComputedValue::Keyword(key)))
}

fn overflow(
    v: &[Component],
    memory: &Budget,
) -> Result<Option<BudgetVec<(Property, Specified)>>, Error> {
    let mut values = v.iter().filter(|v| !v.whitespace());
    let Some(a) = values.next() else {
        return Ok(None);
    };
    let b = values.next().unwrap_or(a);
    if values.next().is_some() {
        return Ok(None);
    }
    let Some(a) = keyword(core::slice::from_ref(a), OVERFLOW) else {
        return Ok(None);
    };
    let Some(b) = keyword(core::slice::from_ref(b), OVERFLOW) else {
        return Ok(None);
    };
    let mut output = td_alloc::BudgetVec::with_capacity(memory, 2)?;
    output.try_push((OverflowX, a))?;
    output.try_push((OverflowY, b))?;
    Ok(Some(output))
}

/// `list-style`: a position, an image and a type, each at most once, in
/// any order. No image is computed, so `none`, a URL or another `<image>`
/// function in its slot is accepted and dropped; a lone `none` sets the type, two set both.
fn list_style(
    v: &[Component],
    memory: &Budget,
) -> Result<Option<BudgetVec<(Property, Specified)>>, Error> {
    let mut position = None;
    let mut kind = None;
    let mut image = false;
    let mut nones = 0usize;
    for c in v.iter().filter(|c| !c.whitespace()) {
        let one = core::slice::from_ref(c);
        if c.ident().is_some_and(|n| n.eq_ignore_ascii_case("none")) {
            nones += 1;
        } else if let Some(value) = keyword(one, LIST_STYLE_POSITIONS) {
            if Option::replace(&mut position, value).is_some() {
                return Ok(None);
            }
        } else if let Some(value) = keyword(one, LIST_STYLE_TYPES) {
            if Option::replace(&mut kind, value).is_some() {
                return Ok(None);
            }
        } else if matches!(c, Component::Token(Token::Url(_)))
            || matches!(c, Component::Function { name, .. }
                if IMAGE_FUNCTIONS.iter().any(|f| name.eq_ignore_ascii_case(f)))
        {
            if core::mem::replace(&mut image, true) {
                return Ok(None);
            }
        } else {
            return Ok(None);
        }
    }
    // Each none fills an empty image or type slot, the type first.
    let free = usize::from(kind.is_none()) + usize::from(!image);
    if nones > free || (position.is_none() && kind.is_none() && !image && nones == 0) {
        return Ok(None);
    }
    if nones > 0 && kind.is_none() {
        kind = Some(Specified::Ready(ComputedValue::Keyword("none")));
    }
    let mut output = td_alloc::BudgetVec::with_capacity(memory, LIST_STYLE.len())?;
    output.try_push((ListStyleType, kind.unwrap_or(Specified::Initial)))?;
    output.try_push((ListStylePosition, position.unwrap_or(Specified::Initial)))?;
    Ok(Some(output))
}

/// `flex` (Flexbox 1 §7.1): `none` (0 0 auto), `auto` (1 1 auto), or
/// `<grow> <shrink>? || <basis>`, an omitted factor 1 and an omitted
/// basis 0%. A unitless zero is a factor unless two factors precede it.
fn flex(
    v: &[Component],
    memory: &Budget,
) -> Result<Option<BudgetVec<(Property, Specified)>>, Error> {
    let factor = |n: f64| Specified::Ready(ComputedValue::Number(n));
    let mut grow = None;
    let mut shrink = None;
    let mut basis = None;
    // Whether the last component was the grow factor, which a shrink
    // factor must follow directly.
    let mut after_grow = false;
    // `auto` needs no case: a lone basis takes factors of 1.
    if single_ident(v).is_some_and(|name| name.eq_ignore_ascii_case("none")) {
        grow = Some(0.0);
        shrink = Some(0.0);
        basis = Some(Specified::Length(0.0, Unit::Auto));
    } else {
        for c in v.iter().filter(|c| !c.whitespace()) {
            let one = core::slice::from_ref(c);
            if let Component::Token(Token::Number(n)) = c {
                let Some(n) = number(&n.representation).filter(|n| *n >= 0.0) else {
                    return Ok(None);
                };
                let n = n.min(MAX_ABSOLUTE_VALUE);
                if grow.is_none() {
                    grow = Some(n);
                    after_grow = true;
                    continue;
                }
                if after_grow && shrink.is_none() {
                    shrink = Some(n);
                } else if n == 0.0 && shrink.is_some() && basis.is_none() {
                    basis = Some(Specified::Length(0.0, Unit::Px));
                } else {
                    return Ok(None);
                }
            } else {
                let Some(value) = parse(FlexBasis, one, None, memory)? else {
                    return Ok(None);
                };
                if Option::replace(&mut basis, value).is_some() {
                    return Ok(None);
                }
            }
            after_grow = false;
        }
        if grow.is_none() && basis.is_none() {
            return Ok(None);
        }
    }
    let mut output = td_alloc::BudgetVec::with_capacity(memory, 3)?;
    output.try_push((FlexGrow, factor(grow.unwrap_or(1.0))))?;
    output.try_push((FlexShrink, factor(shrink.unwrap_or(1.0))))?;
    output.try_push((
        FlexBasis,
        basis.unwrap_or(Specified::Length(0.0, Unit::Percent)),
    ))?;
    Ok(Some(output))
}

/// `flex-flow`: a direction and a wrap, each at most once, in either
/// order; the one omitted is reset to its initial value.
fn flex_flow(
    v: &[Component],
    memory: &Budget,
) -> Result<Option<BudgetVec<(Property, Specified)>>, Error> {
    let mut direction = None;
    let mut wrap = None;
    for c in v.iter().filter(|c| !c.whitespace()) {
        let one = core::slice::from_ref(c);
        let replaced = if let Some(value) = keyword(one, FLEX_DIRECTIONS) {
            Option::replace(&mut direction, value)
        } else if let Some(value) = keyword(one, FLEX_WRAPS) {
            Option::replace(&mut wrap, value)
        } else {
            return Ok(None);
        };
        if replaced.is_some() {
            return Ok(None);
        }
    }
    if direction.is_none() && wrap.is_none() {
        return Ok(None);
    }
    let mut output = td_alloc::BudgetVec::with_capacity(memory, 2)?;
    output.try_push((FlexDirection, direction.unwrap_or(Specified::Initial)))?;
    output.try_push((FlexWrap, wrap.unwrap_or(Specified::Initial)))?;
    Ok(Some(output))
}

/// `gap`: the row gap, then the column gap, which takes the row's when
/// omitted.
fn gap(
    v: &[Component],
    memory: &Budget,
) -> Result<Option<BudgetVec<(Property, Specified)>>, Error> {
    let mut values = v.iter().filter(|c| !c.whitespace());
    let Some(first) = values.next() else {
        return Ok(None);
    };
    let second = values.next();
    if values.next().is_some() {
        return Ok(None);
    }
    let Some(row) = parse(RowGap, core::slice::from_ref(first), None, memory)? else {
        return Ok(None);
    };
    let column = match second {
        Some(c) => match parse(ColumnGap, core::slice::from_ref(c), None, memory)? {
            Some(column) => column,
            None => return Ok(None),
        },
        None => row.try_clone()?,
    };
    let mut output = td_alloc::BudgetVec::with_capacity(memory, 2)?;
    output.try_push((RowGap, row))?;
    output.try_push((ColumnGap, column))?;
    Ok(Some(output))
}

/// Box Alignment 3's values of the six alignment longhands. `first
/// baseline` computes to `baseline`; a `safe` or `unsafe` overflow
/// position is accepted before a positional value and dropped, td-layout
/// not telling them apart; `justify-items`' `legacy` and a position, in
/// either order, compute to `legacy left`, `legacy right` or `legacy
/// center`.
fn alignment(p: Property, v: &[Component]) -> Option<Specified> {
    let (words, positions, baselines) = match p {
        JustifyContent => (JUSTIFY_CONTENT, JUSTIFY_POSITIONS, false),
        AlignContent => (ALIGN_CONTENT, CONTENT_POSITIONS, true),
        AlignItems => (ALIGN_ITEMS, SELF_POSITIONS, true),
        JustifyItems => (JUSTIFY_ITEMS, JUSTIFY_SELF_POSITIONS, true),
        JustifySelf => (JUSTIFY_SELF, JUSTIFY_SELF_POSITIONS, true),
        _ => (ALIGN_SELF, SELF_POSITIONS, true),
    };
    let mut parts = v.iter().filter(|c| !c.whitespace());
    let first = parts.next()?;
    let Some(second) = parts.next() else {
        return keyword(core::slice::from_ref(first), words);
    };
    if parts.next().is_some() {
        return None;
    }
    if p == JustifyItems {
        let legacy = |c: &Component| c.ident().is_some_and(|n| n.eq_ignore_ascii_case("legacy"));
        let position = match (legacy(first), legacy(second)) {
            (true, false) => Some(second),
            (false, true) => Some(first),
            _ => None,
        };
        if let Some(position) = position {
            return Some(Specified::Ready(ComputedValue::Keyword(
                match syntax::keyword(position.ident()?, &["left", "right", "center"])? {
                    "left" => "legacy left",
                    "right" => "legacy right",
                    _ => "legacy center",
                },
            )));
        }
    }
    let second = core::slice::from_ref(second);
    match syntax::keyword(first.ident()?, &["safe", "unsafe", "first", "last"])? {
        "safe" | "unsafe" => keyword(second, positions),
        "first" if baselines => keyword(second, &["baseline"]),
        "last" if baselines => keyword(second, &["baseline"])
            .map(|_| Specified::Ready(ComputedValue::Keyword("last baseline"))),
        _ => None,
    }
}

/// `place-content`, `place-items` and `place-self` (Box Alignment 3
/// §5.3, §6.3, §6.4; `targets` the align then the justify longhand): an
/// align value and an optional justify value, which copies the align
/// one when omitted, but for `place-content`'s baselines, which
/// justify-content lacks and whose copy is `start`.
fn place(
    targets: &[Property],
    v: &[Component],
    memory: &Budget,
) -> Result<Option<BudgetVec<(Property, Specified)>>, Error> {
    let [align, justify] = targets else {
        return Ok(None);
    };
    // An align value is one word or two: try the split after each.
    let words = v.iter().enumerate().filter(|(_, c)| !c.whitespace());
    for (i, _) in words.take(2) {
        let Some((head, tail)) = v.split_at_checked(i + 1) else {
            break;
        };
        let Some(first) = alignment(*align, head) else {
            continue;
        };
        let second = if tail.iter().all(Component::whitespace) {
            alignment(*justify, head).or_else(|| {
                matches!(
                    first,
                    Specified::Ready(ComputedValue::Keyword("baseline" | "last baseline"))
                )
                .then_some(Specified::Ready(ComputedValue::Keyword("start")))
            })
        } else {
            alignment(*justify, tail)
        };
        let Some(second) = second else {
            continue;
        };
        let mut output = td_alloc::BudgetVec::with_capacity(memory, 2)?;
        output.try_push((*align, first))?;
        output.try_push((*justify, second))?;
        return Ok(Some(output));
    }
    Ok(None)
}

/// `border-spacing` (CSS 2.2 §17.6.1), one longhand: one length for both
/// axes, or the horizontal then the vertical; nonnegative, no percentage.
fn border_spacing(v: &[Component], memory: &Budget) -> Result<Option<Specified>, Error> {
    let mut values = v.iter().filter(|c| !c.whitespace());
    let axis = |c: Option<&Component>| -> Result<Option<Axis>, Error> {
        let Some(c) = c else {
            return Ok(None);
        };
        parse_axis(BorderSpacing, c)
    };
    let Some(x) = axis(values.next())? else {
        return Ok(None);
    };
    let y = match values.next() {
        Some(c) => match axis(Some(c))? {
            Some(y) => y,
            None => return Ok(None),
        },
        None => x,
    };
    if values.next().is_some() {
        return Ok(None);
    }
    Ok(Some(Specified::Spacing(BudgetShared::new(memory, (x, y))?)))
}

fn border(
    v: &[Component],
    targets: &[Property],
    memory: &Budget,
) -> Result<Option<BudgetVec<(Property, Specified)>>, Error> {
    let mut width = None;
    let mut style = None;
    let mut color = None;
    let mut count = 0;
    for c in v.iter().filter(|c| !c.whitespace()) {
        count += 1;
        if count > 3 {
            return Ok(None);
        }
        let one = core::slice::from_ref(c);
        if let Some(v) = keyword(one, STYLES) {
            if Option::replace(&mut style, v).is_some() {
                return Ok(None);
            }
        } else if let Some(v) = parse_color(one)? {
            if Option::replace(&mut color, v).is_some() {
                return Ok(None);
            }
        } else if let Some(v) = parse_length(BorderTopWidth, one, memory)? {
            if Option::replace(&mut width, v).is_some() {
                return Ok(None);
            }
        } else {
            return Ok(None);
        }
    }
    if count == 0 {
        return Ok(None);
    }
    let mut output = td_alloc::BudgetVec::with_capacity(memory, targets.len())?;
    for property in targets {
        let value = if property.border() {
            &width
        } else if property.border_color() {
            &color
        } else {
            &style
        };
        output.try_push((
            *property,
            match value {
                Some(value) => value.try_clone()?,
                None => Specified::Initial,
            },
        ))?;
    }
    Ok(Some(output))
}
fn font(
    v: &[Component],
    memory: &Budget,
) -> Result<Option<BudgetVec<(Property, Specified)>>, Error> {
    let mut tokens = v
        .iter()
        .enumerate()
        .filter(|(_, c)| !c.whitespace())
        .peekable();
    let mut normals = 0;
    let mut prefix = td_alloc::BudgetMap::with_capacity(memory, FONT.len())?;
    let size = loop {
        let Some((_, c)) = tokens.next() else {
            return Ok(None);
        };
        let one = core::slice::from_ref(c);
        if let Some(size) = parse_length(FontSize, one, memory)? {
            break size;
        }
        if normals + prefix.len() == 3 {
            return Ok(None);
        }
        if c.ident().is_some_and(|n| n.eq_ignore_ascii_case("normal")) {
            normals += 1;
        } else {
            let found = if let Some(v) = keyword(one, &["italic", "oblique"]) {
                Some((FontStyle, v))
            } else if let Some(v) = keyword(one, &["small-caps"]) {
                Some((FontVariant, v))
            } else {
                weight(one).map(|v| (FontWeight, v))
            };
            let Some((p, value)) = found else {
                return Ok(None);
            };
            if prefix.try_insert(p, value)?.is_some() {
                return Ok(None);
            }
        }
    };
    prefix.try_insert(FontSize, size)?;
    if tokens.peek().is_some_and(|(_, c)| c.delim('/')) {
        let _ = tokens.next();
        let Some((_, c)) = tokens.next() else {
            return Ok(None);
        };
        let Some(height) = parse(LineHeight, core::slice::from_ref(c), None, memory)? else {
            return Ok(None);
        };
        prefix.try_insert(LineHeight, height)?;
    }
    let Some((start, _)) = tokens.next() else {
        return Ok(None);
    };
    let Some(family) = parse_families(v.get(start..).unwrap_or_default(), memory)? else {
        return Ok(None);
    };
    prefix.try_insert(
        FontFamily,
        Specified::Ready(ComputedValue::FontFamily(family)),
    )?;
    let mut output = td_alloc::BudgetVec::with_capacity(memory, FONT.len())?;
    for property in FONT {
        output.try_push((
            *property,
            prefix.remove(property).unwrap_or(Specified::Initial),
        ))?;
    }
    Ok(Some(output))
}

/// An integer token, clamped to the 32-bit range browsers keep `order`
/// and `z-index` in.
fn integer(v: &[Component]) -> Option<Specified> {
    match v {
        [Component::Token(Token::Number(n))] if n.integer => number(&n.representation)
            .map(|n| n.clamp(f64::from(i32::MIN), f64::from(i32::MAX)))
            .map(|n| Specified::Ready(ComputedValue::Number(n))),
        _ => None,
    }
}

fn word(style: &ComputedStyle, p: Property) -> Option<&'static str> {
    match style.get(p) {
        Some(ComputedValue::Keyword(v)) => Some(*v),
        _ => None,
    }
}
/// What computing a style ends with: border widths of invisible styles,
/// overflow pairs, and blockification of the root, a float, an
/// absolutely positioned box and a flex or grid item, a child of a
/// `flex`, `inline-flex`, `grid` or `inline-grid` box (`parent` its
/// computed style); the last two's `float` computes to `none` (CSS 2.2
/// §9.7, Flexbox 1 §4, Grid 2 §6.1).
pub(super) fn finish(
    style: &mut ComputedStyle,
    parent: Option<&ComputedStyle>,
) -> Result<(), Error> {
    for (width, kind) in BORDERS.iter().zip(BORDER_STYLES) {
        if matches!(word(style, *kind), Some("none" | "hidden")) {
            style.set(*width, ComputedValue::Length(Length::Px(0.0)))?;
        }
    }
    let x = word(style, OverflowX);
    let y = word(style, OverflowY);
    for (p, own, other) in [(OverflowX, x, y), (OverflowY, y, x)] {
        if !matches!(other, Some("visible" | "clip")) {
            let next = match own {
                Some("visible") => Some("auto"),
                Some("clip") => Some("hidden"),
                _ => None,
            };
            if let Some(next) = next {
                style.set(p, ComputedValue::Keyword(next))?;
            }
        }
    }
    // An absolutely positioned box does not float (CSS 2.2 §9.7).
    let absolute = matches!(word(style, Position), Some("absolute" | "fixed"));
    let floated = matches!(word(style, Float), Some("left" | "right"));
    let item = parent.is_some_and(|p| {
        matches!(
            word(p, Display),
            Some("flex" | "inline-flex" | "grid" | "inline-grid")
        )
    });
    if (item || absolute) && floated {
        style.set(Float, ComputedValue::Keyword("none"))?;
    }
    if parent.is_none() || floated || item || absolute {
        let next = match word(style, Display) {
            Some("inline-table") => Some("table"),
            Some("inline-flex") => Some("flex"),
            Some("inline-grid") => Some("grid"),
            Some(
                "inline" | "inline-block" | "table-row-group" | "table-header-group"
                | "table-footer-group" | "table-row" | "table-cell" | "table-column-group"
                | "table-column" | "table-caption",
            ) => Some("block"),
            _ => None,
        };
        if let Some(next) = next {
            style.set(Display, ComputedValue::Keyword(next))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod flex_tests;
#[cfg(test)]
mod tests;
