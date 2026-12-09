//! Paint layers by stacking (td-web/DESIGN.md §10, "Painting"): CSS 2.2
//! appendix E's order, a stacking context's negative `z-index` children,
//! then its own content, then its positioned descendants and `z-index: 0`
//! children in tree order, then its positive ones, each a layer painted
//! whole before the next.
use crate::page::Styled;
use crate::tree::NONE;
use td_alloc::{Budget, BudgetError, BudgetVec};
use td_css::values::{ComputedValue, Property};
use td_css::ComputedStyle;
use td_layout::block::Layout;

/// Each geometry's paint layer, from 0, for its own box (`layer`) and for
/// the lines and markers it lays (`inner`): a stacking context's box lies
/// under its negative children, its content over them. Whether
/// `opacity: 0` on it or an ancestor hides it; how many layers there are.
pub(crate) struct Layers {
    pub layer: BudgetVec<u32>,
    pub inner: BudgetVec<u32>,
    pub faded: BudgetVec<bool>,
    pub count: u32,
    /// Each layer's: whether it is a fixed box's or within one.
    pub pinned: BudgetVec<bool>,
}

/// A layer's owner: a stacking context, or a positioned box that makes
/// none (`z-index: auto`), whose content is painted as one; its geometry
/// (`NONE` for the root context), the context it stacks in, where it
/// stacks there (0 negative, 2 zero or auto, 3 positive), its `z-index`
/// and its place in tree order.
#[derive(Clone, Copy)]
struct Owner {
    geometry: u32,
    parent: u32,
    phase: u8,
    z: i32,
    rank: u32,
    context: bool,
    pinned: bool,
}

pub(crate) fn keyword(style: &ComputedStyle, p: Property) -> &str {
    match style.get(p) {
        Some(ComputedValue::Keyword(k)) => k,
        _ => "",
    }
}

fn number(style: &ComputedStyle, p: Property) -> Option<f64> {
    match style.get(p) {
        Some(ComputedValue::Number(n)) if n.is_finite() => Some(*n),
        _ => None,
    }
}

/// The layers of `layout`'s geometry, `painted` in tree order with its
/// `parents`; None where no box is positioned or translucent, so the
/// page paints as one layer.
pub(crate) fn layers(
    layout: &Layout,
    styled: &Styled,
    painted: &[u32],
    parents: &[u32],
    memory: &Budget,
) -> Result<Option<Layers>, BudgetError> {
    let style = |at: u32| {
        layout
            .boxes
            .get(at as usize)
            .and_then(|g| styled.style(g.style))
    };
    let stacks = |s: &ComputedStyle| {
        keyword(s, Property::Position) != "static"
            || number(s, Property::Opacity).is_some_and(|o| o < 1.0)
    };
    if !painted.iter().any(|&at| style(at).is_some_and(stacks)) {
        return Ok(None);
    }
    let count = layout.boxes.len();
    let mut owners: BudgetVec<Owner> = BudgetVec::new(memory)?;
    owners.try_push(Owner {
        geometry: NONE,
        parent: NONE,
        phase: 1,
        z: 0,
        rank: 0,
        context: true,
        pinned: false,
    })?;
    // Each geometry's owner and the context it is in, by owner index.
    let mut owner_of = BudgetVec::filled(memory, count, 0u32)?;
    let mut context_of = BudgetVec::filled(memory, count, 0u32)?;
    let mut faded = BudgetVec::filled(memory, count, false)?;
    for (rank, &at) in painted.iter().enumerate() {
        let Some(s) = style(at) else {
            continue;
        };
        let parent = parents.get(at as usize).copied().unwrap_or(NONE);
        let up = |list: &BudgetVec<u32>| list.get(parent as usize).copied().unwrap_or(0);
        let (owner, context) = (up(&owner_of), up(&context_of));
        let opacity = number(s, Property::Opacity).unwrap_or(1.0);
        let hidden = faded.get(parent as usize).copied().unwrap_or(false) || opacity <= 0.0;
        if let Some(slot) = faded.get_mut(at as usize) {
            *slot = hidden;
        }
        let position = keyword(s, Property::Position);
        let positioned = position != "static";
        // z-index applies to a positioned box (and to flex and grid
        // items, which td leaves out); a fixed or sticky box makes a
        // context whatever its z-index (Positioned Layout 3 §4.1).
        let z = number(s, Property::ZIndex)
            .filter(|_| positioned)
            .map(|z| z as i32);
        let makes = z.is_some() || opacity < 1.0 || matches!(position, "fixed" | "sticky");
        let (own, within) = if positioned || makes {
            let index = u32::try_from(owners.len()).unwrap_or(NONE);
            owners.try_push(Owner {
                geometry: at,
                parent: context,
                phase: match z {
                    Some(z) if z < 0 => 0,
                    Some(z) if z > 0 => 3,
                    _ => 2,
                },
                z: z.unwrap_or(0),
                rank: u32::try_from(rank).unwrap_or(NONE),
                context: makes,
                pinned: position == "fixed"
                    || owners.get(context as usize).is_some_and(|o| o.pinned),
            })?;
            (index, if makes { index } else { context })
        } else {
            (owner, context)
        };
        if let Some(slot) = owner_of.get_mut(at as usize) {
            *slot = own;
        }
        if let Some(slot) = context_of.get_mut(at as usize) {
            *slot = within;
        }
    }
    drop(context_of);
    // Each context's children together, in their order there.
    let mut order = td_alloc::BudgetVec::with_capacity(memory, owners.len())?;
    for index in 1..owners.len() {
        order.try_push(u32::try_from(index).unwrap_or(NONE))?;
    }
    let key = |index: &u32| {
        owners
            .get(*index as usize)
            .map(|o| (o.parent, o.phase, o.z, o.rank))
            .unwrap_or((NONE, 0, 0, 0))
    };
    order.sort_unstable_by_key(key);
    let children = |context: u32| {
        let from = order.partition_point(|i| key(i).0 < context);
        let to = order.partition_point(|i| key(i).0 <= context);
        (from, to)
    };
    // Each owner's layer, depth first: a context's own box (its
    // background and borders), its negative children, its own content,
    // then the rest (CSS 2.2 appendix E, steps 1 to 3, then 4 to 9).
    let mut layer_of = BudgetVec::filled(memory, owners.len(), 0u32)?;
    let mut back_of = BudgetVec::filled(memory, owners.len(), 0u32)?;
    let mut next = 0u32;
    // (context, its next child in `order`, its end, its content laid)
    let mut stack: BudgetVec<(u32, usize, usize, bool)> = BudgetVec::new(memory)?;
    let (from, to) = children(0);
    stack.try_push((0, from, to, false))?;
    while let Some(top) = stack.last_mut() {
        let (context, at, end, laid) = *top;
        let child = order.get(at).copied().filter(|_| at < end);
        let phase = child
            .and_then(|c| owners.get(c as usize))
            .map_or(u8::MAX, |o| o.phase);
        if !laid && phase > 0 {
            top.3 = true;
            if let Some(slot) = layer_of.get_mut(context as usize) {
                *slot = next;
            }
            next = next.saturating_add(1);
            continue;
        }
        let Some(child) = child else {
            stack.pop();
            continue;
        };
        top.1 = at + 1;
        let is_context = owners.get(child as usize).is_some_and(|o| o.context);
        if is_context {
            if let Some(slot) = back_of.get_mut(child as usize) {
                *slot = next;
            }
            next = next.saturating_add(1);
            let (from, to) = children(child);
            stack.try_push((child, from, to, false))?;
        } else {
            if let Some(slot) = layer_of.get_mut(child as usize) {
                *slot = next;
            }
            next = next.saturating_add(1);
        }
    }
    let mut layer = td_alloc::BudgetVec::with_capacity(memory, count)?;
    let mut inner = td_alloc::BudgetVec::with_capacity(memory, count)?;
    // The layers of fixed boxes and what they hold, drawn unscrolled:
    // each pinned owner's content layer, and a context's back layer too
    // (`back_of` is set for contexts alone; a non-context's 0 is no
    // layer of its).
    let mut pinned = BudgetVec::filled(memory, next.max(1) as usize, false)?;
    for (o, owner) in owners.iter().enumerate() {
        if !owner.pinned {
            continue;
        }
        let back = back_of.get(o).copied().filter(|_| owner.context);
        for layer in [layer_of.get(o).copied(), back].into_iter().flatten() {
            if let Some(slot) = pinned.get_mut(layer as usize) {
                *slot = true;
            }
        }
    }
    for (at, owner) in owner_of.iter().enumerate() {
        let o = owners.get(*owner as usize);
        let content = layer_of.get(*owner as usize).copied().unwrap_or(0);
        // A context's own box lies under its negative children.
        let own = o.is_some_and(|o| o.context && o.geometry as usize == at && *owner != 0);
        let back = back_of.get(*owner as usize).copied().unwrap_or(0);
        layer.try_push(if own { back } else { content })?;
        inner.try_push(content)?;
    }
    Ok(Some(Layers {
        layer,
        inner,
        faded,
        count: next.max(1),
        pinned,
    }))
}

/// `items` (indexes) stably ordered by `layer_of` each, and where each of
/// `count` layers starts among them, the last entry their end.
pub(crate) fn by_layer(
    len: usize,
    count: u32,
    memory: &Budget,
    layer_of: impl Fn(usize) -> u32,
) -> Result<(BudgetVec<u32>, BudgetVec<u32>), BudgetError> {
    let mut items = td_alloc::BudgetVec::with_capacity(memory, len)?;
    for at in 0..len {
        items.try_push(u32::try_from(at).unwrap_or(NONE))?;
    }
    items.sort_unstable_by_key(|&at| (layer_of(at as usize), at));
    let starts = starts(&items, count, memory, |&at| layer_of(at as usize))?;
    Ok((items, starts))
}

/// Where each of `count` layers starts in `items`, ordered by `layer_of`,
/// the last entry their end.
pub(crate) fn starts<T>(
    items: &[T],
    count: u32,
    memory: &Budget,
    layer_of: impl Fn(&T) -> u32,
) -> Result<BudgetVec<u32>, BudgetError> {
    let mut out = td_alloc::BudgetVec::with_capacity(memory, count as usize + 1)?;
    for layer in 0..=count {
        let at = items.partition_point(|item| layer_of(item) < layer);
        out.try_push(u32::try_from(at).unwrap_or(NONE))?;
    }
    Ok(out)
}

/// Whether `visibility` hides a box's own painting.
pub(crate) fn hidden(style: &ComputedStyle) -> bool {
    matches!(keyword(style, Property::Visibility), "hidden" | "collapse")
}
