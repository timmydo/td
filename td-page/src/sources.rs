//! An `img`'s sources (td-web/DESIGN.md §10, "Subresources"): HTML's
//! "parse a srcset attribute", read lazily with no allocation, and the
//! one candidate chosen for an environment, from its `picture`'s
//! `source`s or its own. Parsing and choosing only:
//! the caller fetches, and td-mail, which takes only `src`, never calls
//! it.

use std::cell::Cell;

use crate::tree::{SourceWalk, Tree};
use td_alloc::Budget;
use td_css::conditions;
use td_html::document::NodeId;

/// The environment a candidate is chosen for, as `sheets::environment`
/// makes it: named here so a caller need not depend on td-css.
pub use td_css::conditions::Environment;

/// The most bytes of a `srcset` read; a longer one counts as absent.
pub const MAX_SRCSET_BYTES: usize = 64 * 1024;
/// The most candidates of a `srcset` considered; the rest are ignored.
pub const MAX_CANDIDATES: usize = 64;
/// The greatest `x` descriptor taken; a greater one drops its candidate.
pub const MAX_DENSITY: f64 = 1000.0;
/// The most `source`s of a `picture` read before its `img`.
pub const MAX_SOURCES: usize = 16;
/// The most children of a `picture` walked before its `img`, sources
/// among them.
pub const MAX_PICTURE_CHILDREN: usize = 256;

/// A candidate's descriptor: a pixel density, or a width in pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Descriptor {
    Density(f64),
    Width(u32),
}

/// One image candidate of a `srcset`: its URL as written, at byte `at`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Candidate<'a> {
    pub url: &'a str,
    pub at: usize,
    pub descriptor: Descriptor,
}

/// The candidates of a `srcset`, in order, those in error left out.
pub struct Candidates<'a> {
    input: &'a str,
    pos: usize,
}

impl<'a> Candidates<'a> {
    pub fn new(input: &'a str) -> Self {
        Self { input, pos: 0 }
    }
}

/// HTML's ASCII white space: tab, line feed, form feed, return, space.
fn space(byte: u8) -> bool {
    matches!(byte, b'\t' | b'\n' | b'\x0c' | b'\r' | b' ')
}

#[derive(Clone, Copy)]
enum State {
    In,
    Parens,
    After,
}

/// HTML's descriptor parser, fed one descriptor at a time.
#[derive(Default)]
struct Parsed {
    width: Option<u32>,
    density: Option<f64>,
    height: Option<u32>,
    error: bool,
}

impl Parsed {
    fn feed(&mut self, descriptor: &str) {
        let (Some(&last), Some(number)) = (
            descriptor.as_bytes().last(),
            descriptor.get(..descriptor.len().saturating_sub(1)),
        ) else {
            self.error = true;
            return;
        };
        match last {
            b'w' if self.width.is_none() && self.density.is_none() => {
                match integer(number).filter(|&n| n > 0) {
                    Some(n) => self.width = Some(n),
                    None => self.error = true,
                }
            }
            b'x' if self.width.is_none() && self.density.is_none() && self.height.is_none() => {
                match float(number).filter(|n| (0.0..=MAX_DENSITY).contains(n)) {
                    // -0x is no less than zero: a density of 0.
                    Some(n) => self.density = Some(n + 0.0),
                    None => self.error = true,
                }
            }
            b'h' if self.height.is_none() && self.density.is_none() => {
                match integer(number).filter(|&n| n > 0) {
                    Some(n) => self.height = Some(n),
                    None => self.error = true,
                }
            }
            _ => self.error = true,
        }
    }

    fn descriptor(&self) -> Option<Descriptor> {
        if self.error || (self.height.is_some() && self.width.is_none()) {
            return None;
        }
        Some(match (self.width, self.density) {
            (Some(width), _) => Descriptor::Width(width),
            (None, Some(density)) => Descriptor::Density(density),
            (None, None) => Descriptor::Density(1.0),
        })
    }
}

/// A valid non-negative integer: ASCII digits alone, within u32.
fn integer(text: &str) -> Option<u32> {
    if text.is_empty() {
        return None;
    }
    text.bytes().try_fold(0u32, |n, b| {
        b.is_ascii_digit()
            .then(|| n.checked_mul(10)?.checked_add(u32::from(b - b'0')))
            .flatten()
    })
}

/// A valid floating-point number: `-`?, digits with an optional
/// fraction or a fraction alone, then an optional exponent.
fn float(text: &str) -> Option<f64> {
    let bytes = text.as_bytes();
    let mut at = usize::from(bytes.first() == Some(&b'-'));
    let digits = |at: &mut usize| {
        let start = *at;
        while bytes.get(*at).is_some_and(u8::is_ascii_digit) {
            *at += 1;
        }
        *at > start
    };
    let whole = digits(&mut at);
    if bytes.get(at) == Some(&b'.') {
        at += 1;
        if !digits(&mut at) {
            return None;
        }
    } else if !whole {
        return None;
    }
    if matches!(bytes.get(at), Some(b'e' | b'E')) {
        at += 1;
        if matches!(bytes.get(at), Some(b'-' | b'+')) {
            at += 1;
        }
        if !digits(&mut at) {
            return None;
        }
    }
    (at == bytes.len())
        .then(|| text.parse::<f64>().ok())
        .flatten()
        .filter(|n| n.is_finite())
}

impl<'a> Iterator for Candidates<'a> {
    type Item = Candidate<'a>;

    fn next(&mut self) -> Option<Candidate<'a>> {
        let bytes = self.input.as_bytes();
        loop {
            while bytes.get(self.pos).is_some_and(|&b| space(b) || b == b',') {
                self.pos += 1;
            }
            if self.pos >= bytes.len() {
                return None;
            }
            let start = self.pos;
            while bytes.get(self.pos).is_some_and(|&b| !space(b)) {
                self.pos += 1;
            }
            let mut end = self.pos;
            let mut parsed = Parsed::default();
            if end.checked_sub(1).and_then(|i| bytes.get(i)) == Some(&b',') {
                // Trailing commas end the candidate, with no descriptors.
                while end > start && bytes.get(end - 1) == Some(&b',') {
                    end -= 1;
                }
            } else {
                self.descriptors(&mut parsed);
            }
            // Split at ASCII bytes alone, so on scalar boundaries.
            let (Some(url), Some(descriptor)) = (self.input.get(start..end), parsed.descriptor())
            else {
                continue;
            };
            return Some(Candidate {
                url,
                at: start,
                descriptor,
            });
        }
    }
}

impl Candidates<'_> {
    /// HTML's descriptor tokenizer from `pos`, past the candidate's comma
    /// if it has one. Each descriptor is a run of the input: parentheses
    /// keep white space and commas within it.
    fn descriptors(&mut self, parsed: &mut Parsed) {
        let bytes = self.input.as_bytes();
        while bytes.get(self.pos).is_some_and(|&b| space(b)) {
            self.pos += 1;
        }
        let mut state = State::In;
        let mut current: Option<usize> = None;
        let mut feed = |from: Option<usize>, to: usize| {
            if let Some(text) = from.and_then(|from| self.input.get(from..to)) {
                parsed.feed(text);
            }
        };
        loop {
            let c = bytes.get(self.pos).copied();
            match state {
                State::In => match c {
                    Some(b) if space(b) => {
                        feed(current.take(), self.pos);
                        state = State::After;
                    }
                    Some(b',') => {
                        feed(current.take(), self.pos);
                        self.pos += 1;
                        return;
                    }
                    Some(b'(') => {
                        current.get_or_insert(self.pos);
                        state = State::Parens;
                    }
                    None => {
                        feed(current.take(), self.pos);
                        return;
                    }
                    Some(_) => {
                        current.get_or_insert(self.pos);
                    }
                },
                State::Parens => match c {
                    Some(b')') => state = State::In,
                    None => {
                        feed(current.take(), self.pos);
                        return;
                    }
                    Some(_) => {}
                },
                State::After => match c {
                    Some(b) if space(b) => {}
                    None => return,
                    Some(_) => {
                        state = State::In;
                        continue;
                    }
                },
            }
            self.pos += 1;
        }
    }
}

/// Which attribute a chosen URL is in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Attribute {
    Src,
    Srcset,
}

/// The candidate chosen for an image: where its URL is in the tree, an
/// `img`'s `src` or `srcset` or a `source`'s `srcset`, and its density,
/// image pixels to a CSS px. Read with `Tree::candidate`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Chosen {
    pub holder: NodeId,
    pub attribute: Attribute,
    /// The URL's bytes in a `srcset`; unread for `src`.
    pub span: (u32, u32),
    pub density: f64,
}

impl Chosen {
    /// An image's `src`, at 1x.
    pub fn src(holder: NodeId) -> Self {
        Self {
            holder,
            attribute: Attribute::Src,
            span: (0, 0),
            density: 1.0,
        }
    }
}

/// The candidate `img` shows in `env`: HTML's "select an image source"
/// and "update the source set", among the candidates `fetchable` takes.
/// `walk` is one `Tree::source_walk` for a run of `select`s, their
/// `img`s in tree order.
///
/// An `img` whose parent is a `picture` takes the first of the
/// picture's `source`s before it (`tree::PictureSources`) whose
/// `srcset` has a candidate, whose `media`, if any, matches `env`
/// (td-css's `media_matches_with_budget`, charged to `memory`; refused,
/// it does not), and whose `type`'s essence, if any, `source_type`
/// takes, ASCII-lowercased; the source's `sizes`, else the `img`'s,
/// sizes its `w` candidates, and the `img`'s `src` is no candidate of
/// it. Else the `img`'s own: its `srcset`, its `w` candidates sized by
/// its `sizes`, with `src` the set's last, at 1x, unless a candidate is
/// 1x or has a width. With no `srcset`, its `src`, whatever `fetchable`
/// says; none without either. A `sizes` is td-css's `source_size`,
/// charged to `memory`; absent or refused, 100vw.
///
/// Chosen: the least density at least the environment's resolution,
/// else the greatest; of equal densities, the first.
pub fn select(
    tree: &Tree,
    walk: &mut SourceWalk<'_>,
    img: NodeId,
    env: &Environment,
    memory: &Budget,
    fetchable: impl Fn(&str) -> bool,
    source_type: impl Fn(&str) -> bool,
) -> Option<Chosen> {
    let short = Cell::new(false);
    choose(
        tree,
        walk,
        img,
        env,
        memory,
        &fetchable,
        &source_type,
        None,
        &short,
    )
}

/// A choice `reselect` did not make: td-css was refused `memory` for a
/// `media` or a `sizes`, which the choice it would have made rests on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Short;

/// `select` again, for a picture already chosen: `Short` where `select`
/// would answer a `media` or `sizes` that td-css was refused memory for
/// as not matching or as 100vw, so the caller keeps the choice it has
/// rather than one made for an environment never evaluated. A `media`
/// or `sizes` refused for its syntax or a limit keeps its meaning.
pub fn reselect(
    tree: &Tree,
    walk: &mut SourceWalk<'_>,
    img: NodeId,
    env: &Environment,
    memory: &Budget,
    fetchable: impl Fn(&str) -> bool,
    source_type: impl Fn(&str) -> bool,
) -> Result<Option<Chosen>, Short> {
    let short = Cell::new(false);
    let chosen = choose(
        tree,
        walk,
        img,
        env,
        memory,
        &fetchable,
        &source_type,
        None,
        &short,
    );
    if short.get() {
        return Err(Short);
    }
    Ok(chosen)
}

/// `reselect` below `ceiling`, a candidate td's own bounds refused for
/// `img`: the holder is chosen as `select` chooses it, and, the
/// ceiling's, only its candidates less dense in `env` than the ceiling
/// is there are taken (`density_in`), the least at least the
/// environment's resolution, else the greatest: the one just below the
/// ceiling, in the environment it was refused in. With none, the `img`'s
/// own set falls to its `src`, at 1x, when the `src` is not of the set
/// (a set with a width or a 1x candidate), names none of its candidates
/// and is not the ceiling;
/// a `source`'s set falls to nothing, the `img`'s `src` no candidate of
/// it. Another holder chosen, in another environment, takes its own
/// candidates whatever the ceiling.
#[allow(clippy::too_many_arguments)]
pub fn select_below(
    tree: &Tree,
    walk: &mut SourceWalk<'_>,
    img: NodeId,
    env: &Environment,
    memory: &Budget,
    fetchable: impl Fn(&str) -> bool,
    source_type: impl Fn(&str) -> bool,
    ceiling: Chosen,
) -> Result<Option<Chosen>, Short> {
    let short = Cell::new(false);
    // An `img`'s `src` past its set (`shape`) is its bottom: nothing of
    // the set is below it.
    let past = ceiling.holder == img
        && ceiling.attribute == Attribute::Src
        && tree
            .srcset(img)
            .is_some_and(|srcset| shape(srcset, &fetchable) != (false, false));
    let limit = if past {
        f64::NEG_INFINITY
    } else {
        density_in(tree, img, ceiling, env, memory)
    };
    let under = Under {
        ceiling,
        limit,
        url: tree.candidate(ceiling).unwrap_or(""),
    };
    let chosen = choose(
        tree,
        walk,
        img,
        env,
        memory,
        &fetchable,
        &source_type,
        Some(under),
        &short,
    );
    if short.get() {
        return Err(Short);
    }
    if chosen.is_some() || ceiling.holder != img || ceiling.attribute == Attribute::Src {
        return Ok(chosen);
    }
    // A `src` in the set was passed by its density already.
    let Some(srcset) = tree.srcset(img) else {
        return Ok(None);
    };
    if shape(srcset, &fetchable) == (false, false) {
        return Ok(None);
    }
    // A `src` naming a candidate of the set, as written, is that one,
    // passed already: the same bytes are not asked for again.
    let member = |src: &str| {
        Candidates::new(srcset)
            .take(MAX_CANDIDATES)
            .any(|candidate| candidate.url == src && fetchable(candidate.url))
    };
    let src = tree
        .src(img)
        .filter(|src| !src.is_empty() && fetchable(src) && !member(src));
    Ok(src.map(|_| Chosen::src(img)))
}

/// A candidate refused, what is chosen below it in its holder's set:
/// its density in the environment chosen in, and its URL as written.
#[derive(Clone, Copy)]
struct Under<'a> {
    ceiling: Chosen,
    limit: f64,
    url: &'a str,
}

/// `select`'s choice, `short` set if td-css was refused memory; below
/// `ceiling`, in its holder's set (`select_below`).
#[allow(clippy::too_many_arguments)]
fn choose(
    tree: &Tree,
    walk: &mut SourceWalk<'_>,
    img: NodeId,
    env: &Environment,
    memory: &Budget,
    fetchable: &impl Fn(&str) -> bool,
    source_type: &impl Fn(&str) -> bool,
    ceiling: Option<Under<'_>>,
    short: &Cell<bool>,
) -> Option<Chosen> {
    let chosen = |holder: NodeId, srcset: &str, sizes: Option<&str>, src: Option<&str>| {
        let under = ceiling.filter(|under| under.ceiling.holder == holder);
        from_set(
            holder, srcset, sizes, src, env, memory, fetchable, under, short,
        )
    };
    let source = walk.first(img, |&source| {
        let Some(srcset) = tree.srcset(source) else {
            return false;
        };
        // In HTML's order: candidates, then media, then type.
        Candidates::new(srcset)
            .take(MAX_CANDIDATES)
            .any(|candidate| fetchable(candidate.url))
            && tree.attribute(source, "media").is_none_or(|media| {
                match conditions::media_matches_with_budget(media, env, memory) {
                    Ok(matches) => matches,
                    Err(td_css::Error::Memory(_)) => {
                        short.set(true);
                        false
                    }
                    Err(_) => false,
                }
            })
            && typed(tree.attribute(source, "type"), source_type)
    });
    if let Some(source) = source {
        let srcset = tree.srcset(source)?;
        let sizes = sizes_of(tree, source, img);
        return chosen(source, srcset, sizes, None);
    }
    let src = tree.src(img).filter(|src| !src.is_empty());
    let Some(srcset) = tree.srcset(img) else {
        // Its `src` alone, refused: nothing below it.
        let refused = ceiling.is_some_and(|under| under.ceiling.holder == img);
        return src.filter(|_| !refused).map(|_| Chosen::src(img));
    };
    chosen(img, srcset, sizes_of(tree, img, img), src)
}

/// Whether `select` may choose other than an `img`'s `src`: it has a
/// `srcset`, or a `source` of its `picture` before it has one. `walk`
/// is one `Tree::source_walk` for a run of these, in tree order.
pub fn has_candidates(tree: &Tree, walk: &mut SourceWalk<'_>, img: NodeId) -> bool {
    tree.srcset(img).is_some()
        || walk
            .first(img, |&source| tree.srcset(source).is_some())
            .is_some()
}

/// The most bytes of a `source`'s `type` essence read; a longer one is no
/// type td takes.
const MAX_ESSENCE: usize = 64;

/// Whether a `source`'s `type`, if any, is one `source_type` takes: its
/// MIME essence, before any `;`, ASCII white space trimmed and
/// lowercased; an empty one is no type, taken.
fn typed(kind: Option<&str>, source_type: &impl Fn(&str) -> bool) -> bool {
    let Some(kind) = kind else {
        return true;
    };
    let essence = kind
        .split(';')
        .next()
        .unwrap_or("")
        .trim_matches(|c: char| c.is_ascii_whitespace());
    if essence.is_empty() {
        return true;
    }
    let mut lower = [0u8; MAX_ESSENCE];
    let Some(slot) = lower.get_mut(..essence.len()) else {
        return false;
    };
    slot.copy_from_slice(essence.as_bytes());
    slot.make_ascii_lowercase();
    std::str::from_utf8(slot).is_ok_and(source_type)
}

/// `chosen`'s density in `env`, `img` the one it was chosen for: a `w`
/// candidate's width over its set's size there, as `select` gives it;
/// else, or with td-css refused memory for its `sizes`, its density as
/// chosen. A layout lays a picture shown at this, so its size follows
/// its `sizes` until another candidate is fetched.
pub fn density_in(
    tree: &Tree,
    img: NodeId,
    chosen: Chosen,
    env: &Environment,
    memory: &Budget,
) -> f64 {
    let width = (chosen.attribute == Attribute::Srcset)
        .then(|| {
            let start = usize::try_from(chosen.span.0).ok()?;
            let rest = tree.srcset(chosen.holder)?.get(start..)?;
            let candidate = Candidates::new(rest).next()?;
            match candidate.descriptor {
                Descriptor::Width(width) if candidate.at == 0 => Some(width),
                _ => None,
            }
        })
        .flatten();
    let Some(width) = width else {
        return chosen.density;
    };
    let short = Cell::new(false);
    let size = set_size(sizes_of(tree, chosen.holder, img), env, memory, &short);
    if short.get() {
        return chosen.density;
    }
    f64::from(width) / size
}

/// The `sizes` that sizes `holder`'s `w` candidates for `img`: its own,
/// else, a `source`, the `img`'s.
fn sizes_of(tree: &Tree, holder: NodeId, img: NodeId) -> Option<&str> {
    tree.sizes(holder)
        .or_else(|| (holder != img).then(|| tree.sizes(img)).flatten())
}

/// A set's size in CSS px: its `sizes`' (td-css's `source_size`, charged
/// to `memory`), absent or refused 100vw; `short` set when td-css was
/// refused memory for it.
fn set_size(sizes: Option<&str>, env: &Environment, memory: &Budget, short: &Cell<bool>) -> f64 {
    match sizes.map(|sizes| conditions::source_size(sizes, env, memory)) {
        Some(Ok(size)) => size,
        Some(Err(td_css::Error::Memory(_))) => {
            short.set(true);
            env.width
        }
        Some(Err(_)) | None => env.width,
    }
}

/// Whether a set's candidates `fetchable` takes have a width, and one
/// 1x: either keeps an `img`'s `src` out of its set.
fn shape(srcset: &str, fetchable: &impl Fn(&str) -> bool) -> (bool, bool) {
    let (mut widths, mut one) = (false, false);
    let candidates = Candidates::new(srcset)
        .take(MAX_CANDIDATES)
        .filter(|candidate| fetchable(candidate.url));
    for candidate in candidates {
        match candidate.descriptor {
            Descriptor::Width(_) => widths = true,
            Descriptor::Density(density) => one |= density == 1.0,
        }
    }
    (widths, one)
}

/// The candidate chosen from `holder`'s `srcset`, its `w` candidates
/// sized by `sizes`, with `src`, an `img`'s, the set's last at 1x unless
/// a candidate is 1x or has a width; when `under` is given, of those
/// less dense than its ceiling, and naming another URL than it, the
/// `src` too unless it names a candidate not below it.
#[allow(clippy::too_many_arguments)]
fn from_set(
    holder: NodeId,
    srcset: &str,
    sizes: Option<&str>,
    src: Option<&str>,
    env: &Environment,
    memory: &Budget,
    fetchable: &impl Fn(&str) -> bool,
    under: Option<Under<'_>>,
    short: &Cell<bool>,
) -> Option<Chosen> {
    // Not the ceiling, nor its bytes again under another descriptor.
    let below = |chosen: &Chosen, url: &str| {
        under.is_none_or(|under| {
            chosen.density < under.limit
                && url != under.url
                && !(chosen.attribute == under.ceiling.attribute
                    && chosen.span == under.ceiling.span)
        })
    };
    let candidates = || {
        Candidates::new(srcset)
            .take(MAX_CANDIDATES)
            .filter(|candidate| fetchable(candidate.url))
    };
    let (widths, one) = shape(srcset, fetchable);
    let size = if widths {
        set_size(sizes, env, memory, short)
    } else {
        env.width
    };
    let mut least: Option<Chosen> = None;
    let mut most: Option<Chosen> = None;
    let mut consider = |chosen: Chosen, url: &str| {
        if !below(&chosen, url) {
            return;
        }
        let density = chosen.density;
        if density >= env.resolution_dppx && least.is_none_or(|l| density < l.density) {
            least = Some(chosen);
        }
        if most.is_none_or(|m| density > m.density) {
            most = Some(chosen);
        }
    };
    // The `src` naming a candidate at or above the ceiling: refused.
    let mut covered = false;
    for candidate in candidates() {
        let density = match candidate.descriptor {
            Descriptor::Density(density) => density,
            // A size of 0 makes it infinitely dense: 0x0 CSS px.
            Descriptor::Width(width) => f64::from(width) / size,
        };
        covered |= src == Some(candidate.url) && under.is_some_and(|u| density >= u.limit);
        let start = u32::try_from(candidate.at).unwrap_or(u32::MAX);
        let end = u32::try_from(candidate.at.saturating_add(candidate.url.len()));
        let chosen = Chosen {
            holder,
            attribute: Attribute::Srcset,
            span: (start, end.unwrap_or(u32::MAX)),
            density,
        };
        consider(chosen, candidate.url);
    }
    if let Some(src) = src.filter(|src| !widths && !one && !covered && fetchable(src)) {
        consider(Chosen::src(holder), src);
    }
    least.or(most)
}

#[cfg(test)]
mod tests;
