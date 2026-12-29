//! A page's own fonts (td-web/DESIGN.md, "Web fonts"): which of its
//! `@font-face` rules a computed style's family list names and matches,
//! a scalar's font among them by their unicode-ranges and character maps,
//! and which a page's text wants fetched. The fonts are td-font's
//! `PageFaces`; their descriptors are kept here beside them.

use td_alloc::{Budget, BudgetError, BudgetVec};
use td_css::fonts::{FaceStyle, FontFace, Format};
use td_css::values::{ComputedValue, Family, Property};
use td_css::ComputedStyle;
use td_font::prose::{PageFaces, TextFamily, MAX_PAGE_FACES};
use td_font::sfnt::FaceBytes;

use crate::page::Styled;

/// The families of a style's list looked up among a page's fonts, at
/// most: a font named past them is not drawn.
pub const CHAIN: usize = 4;
/// The `@font-face` rules a styled page keeps, in cascade order, at
/// most: those with a source td reads.
pub const MAX_RULES: usize = td_css::fonts::MAX_FONT_FACES;
/// Units of work `wanted` spends at most: a family name compared, a
/// scalar of text read, a range looked at.
pub const MAX_WANT_WORK: usize = 4 << 20;
/// Scalars whose font `Coverage` remembers.
const REMEMBERED: usize = 1024;

/// Whether a source's format is one td reads: WOFF 1.0 or 2.0, TrueType,
/// OpenType (whose CFF flavour it then refuses), or none given.
pub fn readable(format: Option<Format>) -> bool {
    matches!(
        format,
        None | Some(Format::Woff | Format::Woff2 | Format::TrueType | Format::OpenType)
    )
}

/// Whether `face` is for `family`, as CSS compares family names.
fn named(face: &FontFace, family: &str) -> bool {
    face.family().eq_ignore_ascii_case(family)
}

/// A rule's copy refused: td-css refuses one only for memory.
fn memory(error: td_css::Error) -> BudgetError {
    match error {
        td_css::Error::Memory(error) => error,
        _ => BudgetError::Limit,
    }
}

/// Why a font was not taken among a page's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// td-font's reader refused its bytes, or `MAX_PAGE_FACES` are held.
    Font(td_font::sfnt::Error),
    Memory(BudgetError),
}

impl From<BudgetError> for Refused {
    fn from(error: BudgetError) -> Self {
        Self::Memory(error)
    }
}

/// A page's own fonts: td-font's faces, by place, each with a copy of its
/// rule. Immutable once made: a font more is a new set (`with`).
pub struct PageFonts {
    fonts: BudgetVec<FontFace>,
    faces: PageFaces,
}

impl PageFonts {
    /// None, in `budget`.
    pub fn new(budget: &Budget) -> Result<Self, BudgetError> {
        Ok(Self {
            fonts: BudgetVec::new(budget)?,
            faces: PageFaces::default(),
        })
    }

    /// These fonts and `bytes`, described by `face`, its place theirs
    /// and one: refused as td-font's `PageFaces::add` refuses it.
    pub fn with(
        &self,
        face: &FontFace,
        bytes: FaceBytes,
        budget: &Budget,
    ) -> Result<Self, Refused> {
        let faces = self.faces.with(bytes).map_err(Refused::Font)?;
        let mut fonts = td_alloc::BudgetVec::with_capacity(budget, self.fonts.len() + 1)?;
        for font in self.fonts.iter() {
            fonts.try_push(font.try_clone().map_err(memory)?)?;
        }
        fonts.try_push(face.try_clone().map_err(memory)?)?;
        Ok(Self { fonts, faces })
    }

    /// td-font's faces, by place.
    pub fn faces(&self) -> &PageFaces {
        &self.faces
    }

    /// The places of the fonts `style`'s family list names, best matched.
    pub fn chain(&self, style: &ComputedStyle) -> Chain {
        chain(&self.fonts, style)
    }

    /// `scalar`'s font in `chain`: the first, family by family, whose
    /// ranges cover it and whose character map has it.
    pub fn place(&self, chain: Chain, scalar: char, coverage: &mut Coverage) -> Option<u8> {
        for group in chain.0 {
            for place in places(group) {
                let covered = self
                    .fonts
                    .get(usize::from(place))
                    .is_some_and(|font| font.covers(scalar));
                if covered && coverage.maps(&self.faces, place, scalar) {
                    return Some(place);
                }
            }
        }
        None
    }

    /// `scalar`'s family: its font in `chain`, else `base`.
    pub fn family(
        &self,
        chain: Chain,
        base: TextFamily,
        scalar: char,
        coverage: &mut Coverage,
    ) -> TextFamily {
        self.place(chain, scalar, coverage)
            .map_or(base, TextFamily::Page)
    }
}

/// The page fonts a style's family list names, in its order: for each
/// of its first `CHAIN` families that name one, the places of that
/// family's fonts matching the style best, as bits. A family td draws
/// itself (a generic, Noto Sans or Serif) ends it.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Chain([Selection; CHAIN]);

impl Chain {
    pub fn is_empty(self) -> bool {
        self.0.iter().all(Selection::is_empty)
    }
}

const _: () = assert!(MAX_RULES <= MAX_PAGE_FACES && MAX_PAGE_FACES == 256);

/// Bit positions cover all declarations admitted by CSS.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Selection([u64; MAX_RULES.div_ceil(64)]);
impl Selection {
    fn include(&mut self, index: usize) {
        if let Some(word) = self.0.get_mut(index / 64) {
            *word |= 1 << (index % 64);
        }
    }
    pub fn contains(&self, index: usize) -> bool {
        self.0
            .get(index / 64)
            .is_some_and(|word| *word & (1 << (index % 64)) != 0)
    }
    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|&word| word == 0)
    }
    pub fn count(&self) -> usize {
        self.0.iter().map(|word| word.count_ones() as usize).sum()
    }
}

/// Iterate just the matching places, in source order.
fn places(group: Selection) -> impl Iterator<Item = u8> {
    group.0.into_iter().enumerate().flat_map(|(at, mut word)| {
        core::iter::from_fn(move || {
            if word == 0 {
                return None;
            }
            let bit = word.trailing_zeros() as usize;
            word &= word - 1;
            u8::try_from(64 * at + bit).ok()
        })
    })
}

/// Whether td draws `family` itself: `fonts::family` knows it.
fn known(family: &Family) -> bool {
    match family {
        Family::Generic(name) => crate::fonts::generic(name).is_some(),
        Family::Named(name) => crate::fonts::named(name.as_str()).is_some(),
    }
}

/// The style's weight and its italic or oblique.
fn wants(style: &ComputedStyle) -> (u16, FaceStyle) {
    let weight = match style.get(Property::FontWeight) {
        Some(ComputedValue::Weight(weight)) => *weight,
        _ => 400,
    };
    let slant = match style.get(Property::FontStyle) {
        Some(ComputedValue::Keyword("italic")) => FaceStyle::Italic,
        Some(ComputedValue::Keyword("oblique")) => FaceStyle::Oblique,
        _ => FaceStyle::Normal,
    };
    (weight, slant)
}

/// How far a font's style is from the one wanted (CSS Fonts 4 §5.2):
/// italic before oblique before normal for italic, oblique before italic
/// for oblique, normal before oblique before italic for normal.
fn style_rank(wanted: FaceStyle, has: FaceStyle) -> u8 {
    let order = match wanted {
        FaceStyle::Italic => [FaceStyle::Italic, FaceStyle::Oblique, FaceStyle::Normal],
        FaceStyle::Oblique => [FaceStyle::Oblique, FaceStyle::Italic, FaceStyle::Normal],
        FaceStyle::Normal => [FaceStyle::Normal, FaceStyle::Oblique, FaceStyle::Italic],
    };
    order
        .iter()
        .position(|style| *style == has)
        .map_or(u8::MAX, |rank| rank as u8)
}

/// How far a font's weights are from the one wanted (CSS Fonts 4 §5.2):
/// none within its range; from 400 to 500, heavier up to 500, then
/// lighter, then heavier past 500; below 400 lighter, then heavier;
/// above 500 heavier, then lighter; nearer first within each.
fn weight_rank(wanted: u16, (low, high): (u16, u16)) -> (u8, u16) {
    if (low..=high).contains(&wanted) {
        return (0, 0);
    }
    let heavier = low > wanted;
    let distance = if heavier { low - wanted } else { wanted - high };
    let tier = match (wanted, heavier) {
        (400..=500, true) if low <= 500 => 1,
        (400..=500, false) => 2,
        (400..=500, true) => 3,
        (0..=399, false) | (501.., true) => 1,
        _ => 2,
    };
    (tier, distance)
}

/// `chain` over `fonts`: a page's rules before their fonts come, or its
/// fonts' copies of them after, so both match alike.
fn chain(fonts: &[FontFace], style: &ComputedStyle) -> Chain {
    let mut out = Chain::default();
    let Some(ComputedValue::FontFamily(list)) = style.get(Property::FontFamily) else {
        return out;
    };
    let (weight, slant) = wants(style);
    let mut groups = out.0.iter_mut();
    for entry in list.iter() {
        if known(entry) {
            break;
        }
        let Family::Named(name) = entry else {
            continue;
        };
        let rank = |font: &FontFace| {
            (
                style_rank(slant, font.style()),
                weight_rank(weight, font.weight()),
            )
        };
        let best = fonts
            .iter()
            .filter(|font| named(font, name.as_str()))
            .map(rank)
            .min();
        let Some(best) = best else {
            continue;
        };
        let mut group = Selection::default();
        for (place, font) in fonts.iter().enumerate().take(MAX_RULES) {
            if named(font, name.as_str()) && rank(font) == best {
                group.include(place);
            }
        }
        let Some(slot) = groups.next() else {
            break;
        };
        *slot = group;
    }
    out
}

/// Which page fonts have a scalar, remembered in `REMEMBERED` places
/// charged to the fonts' budget, so a measure kept across paints asks a
/// font's character map (td-font's `PageFaces::maps`, which reads the
/// font's table directory) about a (font, scalar) pair it remembers no
/// more. The places are direct-mapped by the pair, so a pair is asked
/// again once another taking its place was asked: text of more than
/// `REMEMBERED` pairs asks some at every paint. Without its places,
/// refused for memory, it remembers nothing.
#[derive(Default)]
pub struct Coverage {
    remembered: Option<BudgetVec<(u32, bool)>>,
}

impl Coverage {
    /// Places for `fonts`, in their budget.
    pub fn of(fonts: &PageFonts) -> Self {
        Self {
            remembered: BudgetVec::filled(fonts.fonts.budget(), REMEMBERED, (0, false)).ok(),
        }
    }

    fn maps(&mut self, faces: &PageFaces, place: u8, scalar: char) -> bool {
        // Never 0: a place is a byte and a scalar below 2^21.
        let key = ((u32::from(place) + 1) << 21) | u32::from(scalar);
        let slot = (key.wrapping_mul(0x9e37_79b1) >> 22) as usize % REMEMBERED;
        let Some(remembered) = self.remembered.as_mut() else {
            return asked(faces, place, scalar);
        };
        if let Some((at, maps)) = remembered.get(slot) {
            if *at == key {
                return *maps;
            }
        }
        let maps = asked(faces, place, scalar);
        if let Some(entry) = remembered.get_mut(slot) {
            *entry = (key, maps);
        }
        maps
    }

    /// Whether it has its places, so remembers at all.
    pub(crate) fn has_places(&self) -> bool {
        self.remembered.is_some()
    }

    /// Whether it remembers whether the font at `place` has `scalar`. In
    /// tests.
    #[cfg(test)]
    pub(crate) fn remembers(&self, place: u8, scalar: char) -> bool {
        let key = ((u32::from(place) + 1) << 21) | u32::from(scalar);
        let slot = (key.wrapping_mul(0x9e37_79b1) >> 22) as usize % REMEMBERED;
        self.remembered
            .as_ref()
            .and_then(|remembered| remembered.get(slot))
            .is_some_and(|(at, _)| *at == key)
    }
}

/// Whether the font at `place` has `scalar`, asked of its character map;
/// counted in tests.
fn asked(faces: &PageFaces, place: u8, scalar: char) -> bool {
    #[cfg(test)]
    ASKED.with(|asked| asked.set(asked.get() + 1));
    faces.maps(place, scalar)
}

#[cfg(test)]
std::thread_local! {
    /// The character maps this thread asked (`asked`).
    static ASKED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

/// The rules of `rules` the page's text wants, as a mask: bit `i` set
/// wants `rules[i]`, of the first `MAX_RULES`. A rule is wanted when a
/// text box's style names and matches it best (`chain`) and it is in the
/// first of the style's families with a font whose unicode-ranges meet a
/// block of 256 scalars the box's text has, as CSS loads a font only for
/// text in its range. Its work is bounded by `MAX_WANT_WORK`; past it,
/// what was found is wanted.
pub fn wanted(styled: &Styled, rules: &[FontFace]) -> Selection {
    let mut wanted = Selection::default();
    if rules.is_empty() {
        return wanted;
    }
    let mut work = 0usize;
    let document = styled.styled().document();
    let mut last: Option<(td_css::sharing::StyleId, Chain)> = None;
    for b in styled.styled().boxes() {
        if b.kind != td_layout::BoxKind::Text || work > MAX_WANT_WORK {
            continue;
        }
        let chain = match last {
            Some((id, chain)) if id == b.style => chain,
            _ => {
                let Some(style) = styled.style(b.style) else {
                    continue;
                };
                work = work.saturating_add(rules.len().saturating_mul(CHAIN));
                let chain = chain(rules, style);
                last = Some((b.style, chain));
                chain
            }
        };
        if chain.is_empty() {
            continue;
        }
        let Some(text) = document.node(b.node).and_then(|node| node.text()) else {
            continue;
        };
        // The blocks of 256 scalars the text has; past the basic plane,
        // each plane one.
        let mut blocks = [0u64; 5];
        for scalar in text.chars() {
            let scalar = u32::from(scalar);
            let block = if scalar < 0x1_0000 {
                scalar >> 8
            } else {
                256 + (scalar >> 16).min(63)
            };
            if let Some(word) = blocks.get_mut((block / 64) as usize) {
                *word |= 1 << (block % 64);
            }
        }
        work = work.saturating_add(text.len());
        for block in 0..320u32 {
            if blocks.get((block / 64) as usize).copied().unwrap_or(0) & (1 << (block % 64)) == 0 {
                continue;
            }
            let (first, last) = if block < 256 {
                (block << 8, (block << 8) | 0xff)
            } else {
                let plane = block - 256;
                (
                    plane << 16,
                    if plane == 63 {
                        0x10_ffff
                    } else {
                        (plane << 16) | 0xffff
                    },
                )
            };
            for group in chain.0 {
                let mut found = false;
                for place in places(group) {
                    let Some(rule) = rules.get(usize::from(place)) else {
                        continue;
                    };
                    work = work.saturating_add(rule.ranges().len());
                    if rule
                        .ranges()
                        .iter()
                        .any(|&(low, high)| low <= last && first <= high)
                    {
                        wanted.include(usize::from(place));
                        found = true;
                    }
                }
                if found {
                    break;
                }
            }
        }
    }
    wanted
}

/// td-font's test font encoder, so no fetched font takes part.
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
#[path = "../../td-font/tests/fonts/mod.rs"]
mod encoder;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;
    use crate::fonts::Measure;
    use crate::page::tests::{laid, laid_measured, WANT};
    use crate::page::Laid;
    use crate::paint::{paint, Frame, Marks, Scratch};
    use crate::tree::Source;
    use std::sync::Arc;
    use td_draw::{Primitive, Rect};
    use td_font::prose::{FontData, Metrics, Scale};

    use super::encoder::{encoded, encoded_reaching, rectangle, Glyph};

    /// The rules: Fira at 300, 400 and 700, an italic Fira, a Fira for
    /// Cyrillic alone, and Icons.
    const RULES: &str = "<style>\
        @font-face{font-family:Fira;src:url(l.woff);font-weight:300}\
        @font-face{font-family:Fira;src:url(r.woff);unicode-range:U+0-7F}\
        @font-face{font-family:Fira;src:url(b.woff);font-weight:700}\
        @font-face{font-family:Fira;src:url(i.woff);font-style:italic}\
        @font-face{font-family:Fira;src:url(c.woff);unicode-range:U+400-4FF}\
        @font-face{font-family:Icons;src:url(x.ttf)}\
        @font-face{font-family:Skipped;src:url(s.woff2) format('woff2')}\
        </style>";

    /// The rules of a page of `css` styles' paragraph, and its style's
    /// chain over them.
    fn chain_of(style: &str) -> u64 {
        let laid = laid(&format!("{RULES}<p style=\"{style}\">x"));
        let rules = laid.styled().font_rules();
        assert_eq!(rules.len(), 7);
        let fragment = &laid.lines()[0].fragments[0];
        let style = laid.styled().style(fragment.style).unwrap();
        let chain = chain(rules, style);
        assert!(chain.0[2..].iter().all(Selection::is_empty));
        chain.0[0].0[0] | (chain.0[1].0[0] << 32)
    }

    #[test]
    fn a_family_list_names_page_fonts_best_matched_by_style_then_weight() {
        for (style, want) in [
            ("font-family:Fira", 0b10010),
            ("font-family:fira;font-weight:600", 0b100),
            ("font-family:Fira;font-weight:800", 0b100),
            ("font-family:Fira;font-weight:300", 0b1),
            ("font-family:Fira;font-weight:500", 0b10010),
            ("font-family:Fira;font-weight:200", 0b1),
            ("font-family:Fira;font-style:italic", 0b1000),
            (
                "font-family:Fira;font-style:oblique;font-weight:700",
                0b1000,
            ),
            ("font-family:Nope, Icons, Fira", 0b100000 | (0b10010 << 32)),
            ("font-family:serif, Fira", 0),
            ("font-family:Fira, monospace, Icons", 0b10010),
            ("font-family:Skipped", 1 << 6),
        ] {
            assert_eq!(chain_of(style), want, "{style}");
        }
    }

    #[test]
    fn weights_rank_as_css_fonts_matches_them() {
        assert_eq!(weight_rank(400, (300, 500)), (0, 0));
        assert_eq!(weight_rank(450, (500, 500)), (1, 50));
        assert_eq!(weight_rank(450, (300, 300)), (2, 150));
        assert_eq!(weight_rank(450, (600, 600)), (3, 150));
        assert_eq!(weight_rank(300, (200, 200)), (1, 100));
        assert_eq!(weight_rank(300, (400, 400)), (2, 100));
        assert_eq!(weight_rank(600, (700, 700)), (1, 100));
        assert_eq!(weight_rank(600, (500, 500)), (2, 100));
        assert_eq!(style_rank(FaceStyle::Normal, FaceStyle::Oblique), 1);
        assert_eq!(style_rank(FaceStyle::Oblique, FaceStyle::Italic), 1);
        assert_eq!(style_rank(FaceStyle::Italic, FaceStyle::Normal), 2);
    }

    /// A font mapping each of `scalars`, each `advance` units wide.
    fn font(scalars: &[char], advance: u16) -> FaceBytes {
        let glyphs: Vec<(char, Glyph, u16)> = scalars
            .iter()
            .map(|&c| {
                let ink = Glyph::Simple(vec![rectangle(0, 0, i32::from(advance), 500)]);
                (c, ink, advance)
            })
            .collect();
        FaceBytes::from(Arc::<[u8]>::from(encoded(&glyphs, 800, -200)))
    }

    /// Fira for ASCII mapping 'm' and, past its range, 'Ж'; Fira for
    /// Cyrillic mapping 'Ж';
    /// Icons mapping U+E000 and 'm': the page's rules 1, 4 and 5.
    fn page_fonts(styled: &Styled, budget: &Budget) -> Option<PageFonts> {
        let rules = styled.font_rules();
        let fonts = PageFonts::new(budget).unwrap();
        let fonts = fonts
            .with(&rules[1], font(&['m', 'Ж'], 300), budget)
            .unwrap();
        let fonts = fonts.with(&rules[4], font(&['Ж'], 600), budget).unwrap();
        let fonts = fonts
            .with(&rules[5], font(&['\u{e000}', 'm'], 900), budget)
            .unwrap();
        Some(fonts)
    }

    fn laid_in(markup: &str, measure: &mut Measure) -> Laid {
        laid_measured(
            &format!("{RULES}{markup}"),
            Source::Markup,
            WANT,
            measure,
            page_fonts,
            None,
            None,
        )
    }

    fn cell() -> Measure {
        Measure::new(
            Metrics::with_budget_provider(None, Scale::new(1).unwrap(), Budget::new),
            WANT.body,
        )
    }

    #[test]
    fn a_scalar_takes_the_first_font_whose_range_and_map_have_it() {
        let laid = laid_in("<p style='font-family:Fira, Icons'>x", &mut cell());
        let fonts = laid.fonts().unwrap();
        let fragment = &laid.lines()[0].fragments[0];
        let style = laid.styled().style(fragment.style).unwrap();
        let chain = fonts.chain(style);
        let mut coverage = Coverage::default();
        let mut place = |c| fonts.place(chain, c, &mut coverage);
        assert_eq!(place('m'), Some(0));
        assert_eq!(place('Ж'), Some(1));
        // Neither Fira's range holds it: Icons, the next family.
        assert_eq!(place('\u{e000}'), Some(2));
        // Fira's range holds it, its map does not, nor Icons'.
        assert_eq!(place('q'), None);
        assert_eq!(
            fonts.family(chain, TextFamily::Serif, 'q', &mut coverage),
            TextFamily::Serif
        );
        assert_eq!(
            fonts.family(chain, TextFamily::Serif, 'm', &mut coverage),
            TextFamily::Page(0)
        );
    }

    /// Sans and Serif of the encoder's: 'm' and 'q' 800 units wide.
    fn proportional() -> FontData {
        let bytes = encoded(
            &[
                ('m', Glyph::Simple(vec![rectangle(0, 0, 700, 500)]), 800),
                ('q', Glyph::Simple(vec![rectangle(0, 0, 700, 500)]), 800),
                ('0', Glyph::Simple(vec![rectangle(0, 0, 500, 500)]), 600),
            ],
            800,
            -200,
        );
        let bytes = Arc::<[u8]>::from(bytes);
        let four = [bytes.clone(), bytes.clone(), bytes.clone(), bytes];
        FontData::new(four.clone(), four).unwrap()
    }

    #[test]
    fn a_page_is_laid_and_measured_in_its_fonts() {
        let faces = proportional();
        let scale = Scale::new(1).unwrap();
        let mut measure = Measure::new(
            Metrics::with_budget_provider(Some(&faces), scale, Budget::new),
            WANT.body,
        );
        let laid = laid_in(
            "<p style='font-family:Fira;margin:0'>mq<span style=font-family:Icons>\u{e000}",
            &mut measure,
        );
        let line = &laid.lines()[0];
        let width: f64 = line.fragments.iter().map(|f| f.width).sum();
        // 'm' 300 units of Fira's, 'q' Sans's 800 (Fira lacks it), the
        // icon 900 of Icons': 2000 units at 16 px.
        assert_eq!(width, 32.0);
        // The same page without its fonts: Sans's 800, 800 and the
        // icon's cell.
        let mut bare = Measure::new(
            Metrics::with_budget_provider(Some(&faces), scale, Budget::new),
            WANT.body,
        );
        let plain = crate::page::tests::laid_measured(
            &format!("{RULES}<p style='font-family:Fira;margin:0'>mq<span style=font-family:Icons>\u{e000}"),
            Source::Markup,
            WANT,
            &mut bare,
            |_, _| None,
            None,
            None,
        );
        assert!(plain.fonts().is_none());
        let width: f64 = plain.lines()[0].fragments.iter().map(|f| f.width).sum();
        assert_ne!(width, 32.0);
    }

    /// Hit-testing and placing a caret replay the layout through the page
    /// measure given them, as `FontMetrics`, once it follows the layout:
    /// a place is found where its glyph was laid in its page font.
    #[test]
    fn a_place_is_found_where_its_page_font_laid_it() {
        let faces = proportional();
        let scale = Scale::new(1).unwrap();
        let fresh = || {
            Measure::new(
                Metrics::with_budget_provider(Some(&faces), scale, Budget::new),
                WANT.body,
            )
        };
        let laid = laid_in("<p style='font-family:Fira;margin:0'>mq", &mut fresh());
        let line = &laid.lines()[0];
        let (x, y) = (line.fragments[0].x, line.y + 1.0);
        let offset = |measure: &mut Measure, at: f64| {
            let (place, _) = crate::text::place_at(&laid, measure, x + at, y).unwrap();
            place.offset
        };
        let mut measure = fresh();
        measure.follow(&laid);
        // 'm' 300 units of Fira's (4.8 px), 'q' Sans's 800 (12.8 px):
        // 3 px is past the middle of 'm', 12 px past that of 'q'.
        assert_eq!(
            (offset(&mut measure, 3.0), offset(&mut measure, 12.0)),
            (1, 2)
        );
        let (q, _) = crate::text::place_at(&laid, &mut measure, x + 6.0, y).unwrap();
        let (_, caret) = crate::text::locate(&laid, &mut measure, q).unwrap();
        assert!((caret - x - 4.8).abs() < 0.05, "{caret}");
        // Not followed, the measure replays Sans's 'm' (12.8 px).
        let mut unfollowed = fresh();
        assert_eq!(
            (offset(&mut unfollowed, 3.0), offset(&mut unfollowed, 12.0)),
            (0, 1)
        );
    }

    /// A page font whose ink reaches far above its line box widens the
    /// ink bounds of the lines laid with it, over bare td-font metrics.
    #[test]
    fn a_page_fonts_ink_widens_its_lines_bounds() {
        let faces = proportional();
        let scale = Scale::new(1).unwrap();
        let cache = Budget::new(1 << 20).unwrap();
        let bare = || {
            Measure::new(
                Metrics::from_data_in(Some(&faces), scale, &cache),
                WANT.body,
            )
        };
        let markup = format!("{RULES}<p style='font-family:Icons;margin:0'>\u{e000}");
        let tall = |styled: &Styled, budget: &Budget| {
            let glyph = Glyph::Simple(vec![rectangle(0, 0, 900, 3000)]);
            let bytes = encoded_reaching(&[('\u{e000}', glyph, 900)], 800, -200, (-200, 3000));
            let font = FaceBytes::from(Arc::<[u8]>::from(bytes));
            let fonts = PageFonts::new(budget).unwrap();
            Some(fonts.with(&styled.font_rules()[5], font, budget).unwrap())
        };
        let laid = laid_measured(&markup, Source::Markup, WANT, &mut bare(), tall, None, None);
        let plain = laid_measured(
            &markup,
            Source::Markup,
            WANT,
            &mut bare(),
            |_, _| None,
            None,
            None,
        );
        let (above, plain_above) = (laid.line_spans()[0].above, plain.line_spans()[0].above);
        // 3000 units at 16 px is 48 px above the baseline.
        assert!(above > plain_above + 30.0, "{above} {plain_above}");
    }

    /// New fonts forget the chains remembered for the old: the same
    /// style's chain over fonts in other places is taken anew.
    #[test]
    fn new_fonts_forget_the_chains_remembered() {
        let laid = laid_in("<p style='font-family:Fira, Icons'>m", &mut cell());
        let fragment = &laid.lines()[0].fragments[0];
        let style = laid.styled().style(fragment.style).unwrap();
        let budget = Budget::new(16 << 20).unwrap();
        let rules = laid.styled().font_rules();
        let reordered = PageFonts::new(&budget)
            .unwrap()
            .with(&rules[5], font(&['\u{e000}'], 900), &budget)
            .unwrap()
            .with(&rules[1], font(&['m'], 300), &budget)
            .unwrap();
        let mut measure = cell();
        measure.follow(&laid);
        let before = measure.font(style).chain;
        assert_eq!(before, laid.fonts().unwrap().chain(style));
        measure.set_fonts(Some(
            td_alloc::BudgetShared::new(&budget, reordered).unwrap(),
        ));
        let after = measure.font(style).chain;
        assert_ne!(after, before);
        assert_eq!(after, measure.fonts().unwrap().chain(style));
    }

    /// The page fonts' chain a measure remembers is each style's own:
    /// sixty styles, more than it remembers, an Icons one then two Fira
    /// ones in turn, so a remembered place is taken by both, each
    /// measured in its own fonts.
    #[test]
    fn each_style_is_measured_in_its_own_chain() {
        let faces = proportional();
        let scale = Scale::new(1).unwrap();
        let mut measure = Measure::new(
            Metrics::with_budget_provider(Some(&faces), scale, Budget::new),
            WANT.body,
        );
        let spans: String = (0..60)
            .map(|n| {
                let (family, text) = match n % 3 {
                    0 => ("Icons", '\u{e000}'),
                    _ => ("Fira", 'm'),
                };
                format!(
                    "<span style='font-family:{family};line-height:{}px'>{text}</span>",
                    20 + n
                )
            })
            .collect();
        let laid = laid_in(&format!("<p style='margin:0'>{spans}"), &mut measure);
        let width: f64 = laid
            .lines()
            .iter()
            .flat_map(|line| line.fragments.iter())
            .map(|f| f.width)
            .sum();
        // Each icon 900 units of Icons', each 'm' 300 of Fira's: 1500
        // units at 16 px twenty times, each fragment rounded to 1/64 px.
        assert!((width - 20.0 * 24.0).abs() < 1.0, "{width}");
    }

    #[test]
    fn invisible_controls_do_not_hide_the_next_visible_glyph() {
        let faces = proportional().with_wide(&[[0; 36]]);
        let mut measure = Measure::new(
            Metrics::with_budget_provider(Some(&faces), Scale::new(1).unwrap(), Budget::new),
            WANT.body,
        );
        for c in ['\u{200e}', '\u{200f}', '\u{200d}', '\u{fe0f}'] {
            let controls = c.to_string().repeat(crate::paint::MAX_STACKED);
            let markup = format!("<p>{controls}A</p><input value='{controls}A'>");
            let laid = laid_in(&markup, &mut measure);
            let memory = Budget::new(64 << 20).unwrap();
            let mut drawn = String::new();
            let mut described = String::new();
            crate::paint::paint_described(
                &laid,
                &mut measure,
                &frame(),
                frame().pane,
                &Marks::default(),
                &mut Scratch::new(&memory),
                &mut |d| {
                    if let Primitive::Glyph { scalar, .. } = d.primitive {
                        drawn.push(scalar);
                    }
                },
                Some(&mut |e| {
                    described.push(e.scalar);
                    true
                }),
            );
            assert_eq!(drawn, "AA", "{markup:?}");
            assert_eq!(described, "A");
        }
    }

    #[test]
    fn a_paint_draws_each_scalar_from_the_font_that_measured_it() {
        let laid = laid_in(
            "<p style='font-family:Fira, Icons;margin:0'>mq\u{e000}",
            &mut cell(),
        );
        let memory = Budget::new(64 << 20).unwrap();
        let mut scratch = Scratch::new(&memory);
        let frame = Frame {
            pane: Rect {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            },
            x: 0,
            y: 0,
            scale: 1,
            zoom: Default::default(),
            fixed: (0, 0),
        };
        let mut out = Vec::new();
        // A measure without the fonts follows the layout's.
        let mut measure = cell();
        paint(
            &laid,
            &mut measure,
            &frame,
            frame.pane,
            &Marks::default(),
            &mut scratch,
            &mut |d| out.push(d),
        );
        let mut drawn: Vec<(char, TextFamily)> = out
            .iter()
            .filter_map(|d| match d.primitive {
                Primitive::Glyph { scalar, style, .. } => Some((scalar, style.family)),
                _ => None,
            })
            .collect();
        drawn.sort();
        assert_eq!(
            drawn,
            [
                ('m', TextFamily::Page(0)),
                ('q', TextFamily::Sans),
                ('\u{e000}', TextFamily::Page(2)),
            ]
        );
        assert!(measure.fonts().is_some());
        // What the paint learned of the fonts' maps is kept for the next,
        // for its replay and its choice alike: the next asks no map.
        assert!(measure.remembers(0, 'm'));
        assert!(measure.remembers(2, '\u{e000}'));
        let before = asked_so_far();
        let mut again = Vec::new();
        paint(
            &laid,
            &mut measure,
            &frame,
            frame.pane,
            &Marks::default(),
            &mut scratch,
            &mut |d| again.push(d),
        );
        assert_eq!(again.len(), out.len());
        assert_eq!(asked_so_far(), before, "no font's map asked again");
    }

    fn asked_so_far() -> usize {
        super::ASKED.with(|asked| asked.get())
    }

    fn frame() -> Frame {
        Frame {
            pane: Rect {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            },
            x: 0,
            y: 0,
            scale: 1,
            zoom: Default::default(),
            fixed: (0, 0),
        }
    }

    /// A paint cut short where it scans a tabbed fragment gives back the
    /// coverage it lent, as every other end does. Lines laid on one
    /// another, each a fragment of a thousand bytes whose scan is most of
    /// its work, so the paint's work runs out at a scan; a pane tall
    /// enough that their few glyphs do not run out its pixels first.
    #[test]
    fn a_paint_cut_at_a_tabbed_fragment_keeps_what_it_learned() {
        let lines = crate::paint::MAX_PAINT_WORK / td_layout::MAX_FRAGMENT_SCALARS + 64;
        let line = format!(
            "{}m\n",
            "m\t".repeat(td_layout::MAX_FRAGMENT_SCALARS / 2 - 1)
        );
        let laid = laid_in(
            &format!(
                "<pre style='font-family:Fira;margin:0;line-height:0'>{}</pre>",
                line.repeat(lines)
            ),
            &mut cell(),
        );
        let memory = Budget::new(64 << 20).unwrap();
        let mut measure = cell();
        let tall = Frame {
            pane: Rect {
                height: 30_000,
                ..frame().pane
            },
            ..frame()
        };
        let painted = paint(
            &laid,
            &mut measure,
            &tall,
            tall.pane,
            &Marks::default(),
            &mut Scratch::new(&memory),
            &mut |_| {},
        );
        assert!(painted.cut);
        assert!(measure.remembers(0, 'm'));
    }

    /// Fonts that differ (Fira's ASCII font without 'm') replace what was
    /// learned of the old ones, in the measure and in a coverage lent
    /// before they came and given back after.
    #[test]
    fn what_was_learned_of_fonts_goes_with_them() {
        let markup = "<p style=font-family:Fira>m";
        let mapping = laid_in(markup, &mut cell());
        let lacking = laid_measured(
            &format!("{RULES}{markup}"),
            Source::Markup,
            WANT,
            &mut cell(),
            |styled, budget| {
                let rules = styled.font_rules();
                let fonts = PageFonts::new(budget).unwrap();
                Some(fonts.with(&rules[1], font(&['q'], 300), budget).unwrap())
            },
            None,
            None,
        );
        let mut measure = cell();
        measure.follow(&mapping);
        let fragment = &mapping.lines()[0].fragments[0];
        let font = measure.font(mapping.styled().style(fragment.style).unwrap());
        assert_eq!(measure.family_of(font, 'm'), TextFamily::Page(0));
        measure.follow(&lacking);
        assert_eq!(measure.family_of(font, 'm'), font.family);
        let choose = |measure: &mut Measure| {
            let mut resolver = measure.resolver(font);
            let family = resolver.font('m').family;
            measure.give_back(resolver);
            family
        };
        measure.follow(&mapping);
        assert_eq!(choose(&mut measure), TextFamily::Page(0));
        measure.follow(&lacking);
        assert_eq!(choose(&mut measure), font.family);
        measure.follow(&mapping);
        let mut resolver = measure.resolver(font);
        assert_eq!(resolver.font('m').family, TextFamily::Page(0));
        measure.follow(&lacking);
        measure.give_back(resolver);
        let mut resolver = measure.resolver(font);
        assert_eq!(resolver.font('m').family, font.family);
        measure.give_back(resolver);
    }

    /// A resolver asked while another is out remembers nothing, and
    /// given back last does not put its nothing in place of what the
    /// first learned.
    #[test]
    fn a_nested_resolver_leaves_what_the_first_learned() {
        let laid = laid_in("<p style=font-family:Fira>m", &mut cell());
        let mut measure = cell();
        measure.follow(&laid);
        let fragment = &laid.lines()[0].fragments[0];
        let font = measure.font(laid.styled().style(fragment.style).unwrap());
        assert_eq!(measure.family_of(font, 'm'), TextFamily::Page(0));
        let mut outer = measure.resolver(font);
        let mut inner = measure.resolver(font);
        assert_eq!(outer.font('m').family, TextFamily::Page(0));
        assert_eq!(inner.font('m').family, TextFamily::Page(0));
        measure.give_back(outer);
        measure.give_back(inner);
        assert!(measure.remembers(0, 'm'));
    }

    #[test]
    fn the_fonts_a_pages_text_wants_are_those_its_styles_name_for_its_scalars() {
        let wanted_by = |markup: &str| {
            let laid = laid(&format!("{RULES}{markup}"));
            wanted(laid.styled(), laid.styled().font_rules()).0[0]
        };
        // Latin text in Fira at 400: the ASCII rule alone.
        assert_eq!(wanted_by("<p style=font-family:Fira>abc"), 0b10);
        // Cyrillic too: its subset.
        assert_eq!(wanted_by("<p style=font-family:Fira>aЖ"), 0b10010);
        // Bold text: the 700, whose range is every scalar.
        assert_eq!(
            wanted_by("<p style=font-family:Fira;font-weight:bold>a"),
            0b100
        );
        // An icon in a span after Fira text.
        assert_eq!(
            wanted_by("<p style=font-family:Fira>a<i style='font-family:Icons'>\u{e000}</i>"),
            0b100010
        );
        // Text past Fira's ranges, Icons after it: Icons.
        assert_eq!(
            wanted_by("<p style='font-family:Fira, Icons'>\u{e000}"),
            0b100000
        );
        // Named by no style, or after a family td draws: none.
        // What the first family holds wants no later one.
        assert_eq!(wanted_by("<p style='font-family:Fira, Icons'>a"), 0b10);
        assert_eq!(wanted_by("<p>abc"), 0);
        assert_eq!(wanted_by("<p style='font-family:serif, Fira'>abc"), 0);
        assert_eq!(wanted_by("<p style=font-family:Fira></p>"), 0);
    }

    #[test]
    fn woff2_and_every_admitted_rule_can_reach_the_page() {
        let mut markup = "<style>".to_owned();
        for i in 0..td_css::fonts::MAX_FONT_FACES {
            markup.push_str(&format!(
                "@font-face{{font-family:F;src:url({i}.woff2) format('woff2')}}"
            ));
        }
        markup.push_str("</style><p style=font-family:F>x");
        let page = laid(&markup);
        let rules = page.styled().font_rules();
        assert_eq!(rules.len(), td_css::fonts::MAX_FONT_FACES);
        let choices = wanted(page.styled(), rules);
        assert_eq!(choices.count(), rules.len());
        assert!(choices.contains(255));
        let budget = Budget::new(16 << 20).unwrap();
        let mut kept = PageFonts::new(&budget).unwrap();
        let bytes = font(&['m'], 500);
        for rule in rules {
            kept = kept.with(rule, bytes.clone(), &budget).unwrap();
        }
        assert!(kept.faces().get(u8::MAX).is_some());
    }
    #[test]
    fn many_truetype_fonts_are_admitted_by_bytes_not_sixteen_places() {
        let page = laid(&format!("{RULES}<p>x"));
        let budget = Budget::new(16 << 20).unwrap();
        let mut kept = PageFonts::new(&budget).unwrap();
        let bytes = font(&['m'], 500);
        for _ in 0..70 {
            kept = kept
                .with(&page.styled().font_rules()[0], bytes.clone(), &budget)
                .unwrap();
        }
        assert!(kept.faces().get(69).is_some());
    }

    #[test]
    fn a_font_more_is_refused_by_its_bytes_and_the_count() {
        let budget = Budget::new(16 << 20).unwrap();
        let laid = laid(&format!("{RULES}<p>x"));
        let rule = &laid.styled().font_rules()[0];
        let mut fonts = PageFonts::new(&budget).unwrap();
        let junk = FaceBytes::from(Arc::<[u8]>::from(&b"junk"[..]));
        assert!(matches!(
            fonts.with(rule, junk, &budget),
            Err(Refused::Font(_))
        ));
        for _ in 0..MAX_PAGE_FACES {
            fonts = fonts.with(rule, font(&['m'], 500), &budget).unwrap();
        }
        assert!(fonts.faces().get(15).is_some());
        assert!(matches!(
            fonts.with(rule, font(&['m'], 500), &budget),
            Err(Refused::Font(td_font::sfnt::Error::Limit("page faces")))
        ));
        let tight = Budget::new(64).unwrap();
        assert!(matches!(
            PageFonts::new(&tight)
                .unwrap()
                .with(rule, font(&['m'], 500), &tight),
            Err(Refused::Memory(_))
        ));
    }

    #[test]
    fn readable_formats_include_woff2() {
        assert!(readable(Some(Format::Woff2)));
        assert!(readable(None));
        assert!(readable(Some(Format::Woff)));
        assert!(readable(Some(Format::TrueType)));
        assert!(readable(Some(Format::OpenType)));
        for format in [Format::Collection, Format::EmbeddedOpenType, Format::Svg] {
            assert!(!readable(Some(format)), "{format:?}");
        }
    }
}
