//! A laid line's source pieces in document order.
use crate::inline::Line;
use td_html::document::NodeId;

/// A line's piece: a text fragment or a replaced one, by its index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Piece {
    Text(usize),
    Replaced(usize),
}

/// A piece with its places.
#[derive(Clone, Copy, Debug)]
pub struct Item<P> {
    pub piece: Piece,
    pub start: P,
    pub end: P,
}

/// Merge the text and replaced fragments by the caller's document positions.
/// Generated text has no source position. An atomic placeholder encloses
/// its subtree, ending at the last descendant's maximum offset.
pub fn items<'a, P: Ord + 'a>(
    line: &'a Line,
    place: impl Fn(NodeId, usize) -> P + Copy + 'a,
    last_within: impl Fn(NodeId) -> NodeId + 'a,
) -> impl Iterator<Item = Item<P>> + 'a {
    let mut texts = line
        .fragments
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.generated)
        .map(move |(at, f)| Item {
            piece: Piece::Text(at),
            start: place(f.node, f.range.start),
            end: place(f.node, f.range.end),
        })
        .peekable();
    let mut replaced = line
        .replaced
        .iter()
        .enumerate()
        .map(move |(at, r)| Item {
            piece: Piece::Replaced(at),
            start: place(r.node, 0),
            end: if r.atomic {
                place(last_within(r.node), u32::MAX as usize)
            } else {
                place(r.node, 1)
            },
        })
        .peekable();
    core::iter::from_fn(move || match (texts.peek(), replaced.peek()) {
        (Some(text), Some(image)) if image.start < text.start => replaced.next(),
        (Some(_), _) => texts.next(),
        _ => replaced.next(),
    })
}
