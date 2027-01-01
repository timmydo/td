//! Ordered origin/importance cascade over immutable compiled stylesheets.
use crate::conditions::{self, Environment};
use crate::fonts;
use crate::selectors::{Element, MatchBudget, PseudoElement, SelectorList, Specificity};
use crate::syntax;
use crate::values::{
    self, ComputedStyle, Property, Specified, ValueDeclaration, MAX_ABSOLUTE_VALUE,
};
use crate::variables::{self, CustomDeclaration};
use crate::{Error, MAX_DECLARATIONS};
use td_alloc::{Budget, BudgetMap, BudgetShared, BudgetVec};

mod index;
mod layers;
pub use index::MAX_INDEX_ENTRIES;
pub use layers::{valid_layer_name, ImportScope};

pub const MAX_COMPILED_RULES: usize = 24_576;
pub const MAX_COMPILED_DECLARATIONS: usize = MAX_COMPILED_RULES * 4;
pub const MAX_GROUP_DEPTH: usize = 16;
pub const MAX_GROUP_RULES: usize = 32_768;

pub const MAX_SHEETS: usize = 64;
pub const MAX_STYLE_BYTES: usize = 4 * 1024 * 1024;
pub const HTML_UA_CSS: &str = include_str!("html.css");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    UserAgent,
    User,
    Author,
}

impl Origin {
    fn rank(self, important: bool) -> u8 {
        match (self, important) {
            (Self::UserAgent, false) => 0,
            (Self::User, false) => 1,
            (Self::Author, false) => 2,
            (Self::Author, true) => 3,
            (Self::User, true) => 4,
            (Self::UserAgent, true) => 5,
        }
    }
}

/// One input to [`StyleSet::from_sheets`], in cascade order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Sheet<'a> {
    pub origin: Origin,
    pub source: &'a str,
    /// Media query lists that must all match: a `<style media>` or `<link
    /// media>` attribute, then each `@import` list on the way to the sheet.
    /// Empty applies the sheet everywhere, as absent attributes do.
    pub media: &'a [&'a str],
    imports: &'a [ImportScope<'a>],
    number: Option<u32>,
}
impl<'a> Sheet<'a> {
    pub const fn new(origin: Origin, source: &'a str) -> Self {
        Self {
            origin,
            source,
            media: &[],
            imports: &[],
            number: None,
        }
    }
    pub const fn with_media(self, media: &'a [&'a str]) -> Self {
        Self { media, ..self }
    }
    /// Import path from the outermost sheet. Keep it separate from
    /// the body so a stray closing brace cannot escape the layer.
    pub const fn with_imports(self, number: u32, imports: &'a [ImportScope<'a>]) -> Self {
        Self {
            imports,
            number: Some(number),
            ..self
        }
    }
    /// Text, media and layer names against the sheet's input bound. Each
    /// list counts at least one byte, so their number is bounded too, and
    /// the sum stops once past the bound.
    fn bytes(&self) -> usize {
        let mut total = self.source.len();
        if self.imports.len() > MAX_SHEETS {
            return usize::MAX;
        }
        for scope in self.imports {
            total = total.saturating_add(scope.layer.map_or(0, str::len));
        }
        for list in self.media {
            if total > crate::MAX_INPUT_BYTES {
                break;
            }
            total = total.saturating_add(list.len().max(1));
        }
        total
    }
}

/// A sheet `from_sheets` left out: its index in the caller's list, its
/// origin and the bound it met alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub index: usize,
    pub origin: Origin,
    pub error: Error,
}

/// The sheets a compilation left out, in input order; at most MAX_SHEETS.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Refused {
    list: [Option<Refusal>; MAX_SHEETS],
    len: usize,
}
impl Refused {
    const fn new() -> Self {
        Self {
            list: [None; MAX_SHEETS],
            len: 0,
        }
    }
    fn record(&mut self, refusal: Refusal) -> Result<(), Error> {
        *self.list.get_mut(self.len).ok_or(Error::InvalidContext)? = Some(refusal);
        self.len += 1;
        Ok(())
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn iter(&self) -> impl Iterator<Item = &Refusal> {
        self.list.iter().flatten()
    }
}
impl core::fmt::Debug for Refused {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

#[derive(Debug)]
struct Rule {
    selectors: BudgetShared<SelectorList>,
    declarations: BudgetVec<ValueDeclaration>,
    custom: BudgetVec<CustomDeclaration>,
    origin: Origin,
    layer: u32,
}
impl Rule {
    fn priority(&self, important: bool, specificity: Specificity, order: usize) -> Priority {
        Priority {
            rank: self.origin.rank(important),
            inline: false,
            layer: if important { !self.layer } else { self.layer },
            specificity,
            order,
        }
    }
}

#[derive(Debug)]
pub struct StyleSet {
    rules: BudgetVec<Rule>,
    index: index::RuleIndex,
    /// The initial rare group every style that sets none of its
    /// longhands shares.
    rare: BudgetShared<values::Rare>,
    /// The environment's viewport, which viewport units compute against.
    viewport: values::Viewport,
    /// The `@font-face` rules of active groups, in cascade order, at most
    /// MAX_FONT_FACES.
    faces: BudgetVec<fonts::FontFace>,
    omitted: usize,
    first_omitted: Option<fonts::FontFace>,
}

/// Per-call counters, including partial work when computation is refused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ComputeStats {
    pub candidate_rules: usize,
    pub matched_rules: usize,
    pub match_steps: usize,
    /// The part of match_steps that charged inspected string bytes.
    pub match_bytes: usize,
    pub substitution_components: usize,
    pub substitution_bytes: usize,
    /// Declarations of matched rules and inline style taken into the
    /// cascade, custom properties included.
    pub declarations: usize,
    /// The custom ones among declarations.
    pub custom_declarations: usize,
    /// Distinct custom names declared on the element itself, each of which
    /// its computation resolves.
    pub local_custom_properties: usize,
    /// Inherited custom properties copied into the element's changed map.
    pub custom_copies: usize,
    /// Comparison length arguments and grid work the other counters miss, each string byte and
    /// named cell a `var()` value reparsed as `grid-template-areas` rows
    /// tokenizes and two for each area it builds, and each item of a
    /// font-relative track list computed for the element (DESIGN.md §4,
    /// "Grid"). Also counts numeric steps in mixes reading currentcolor.
    pub grid_items: usize,
}

struct Work {
    budget: MatchBudget,
    substitution: variables::Budget,
    stats: ComputeStats,
    #[cfg(test)]
    unindexed: bool,
}

impl Work {
    fn new(memory: &Budget) -> Result<Self, Error> {
        Ok(Self {
            budget: MatchBudget::for_cascade(),
            substitution: variables::Budget::new(memory)?,
            stats: ComputeStats::default(),
            #[cfg(test)]
            unindexed: false,
        })
    }
}

impl StyleSet {
    /// Sheet order is source order. Supply HTML_UA_CSS explicitly if wanted.
    pub fn new(sheets: &[(Origin, &str)]) -> Result<Self, Error> {
        Self::new_with_environment(sheets, &Environment::default())
    }

    pub fn new_with_environment(
        sheets: &[(Origin, &str)],
        environment: &Environment,
    ) -> Result<Self, Error> {
        Self::new_with_environment_and_budget(sheets, environment, &crate::memory()?)
    }
    pub fn new_with_budget(sheets: &[(Origin, &str)], memory: &Budget) -> Result<Self, Error> {
        Self::new_with_environment_and_budget(sheets, &Environment::default(), memory)
    }
    /// The tuple forms stop at the first refusal, a sheet's or the set's.
    pub fn new_with_environment_and_budget(
        sheets: &[(Origin, &str)],
        environment: &Environment,
        memory: &Budget,
    ) -> Result<Self, Error> {
        let at = |index: usize| {
            sheets
                .get(index)
                .map(|&(origin, source)| Sheet::new(origin, source))
        };
        Self::compile(sheets.len(), &at, environment, memory, false).map(|(set, _)| set)
    }

    /// Sheets with media conditions. A sheet a per-sheet bound refuses is
    /// left out, as if never given, and listed in Refused; a set-wide
    /// refusal is the Err.
    pub fn from_sheets(
        sheets: &[Sheet<'_>],
        environment: &Environment,
        memory: &Budget,
    ) -> Result<(Self, Refused), Error> {
        Self::compile(
            sheets.len(),
            &|index| sheets.get(index).copied(),
            environment,
            memory,
            true,
        )
    }

    /// The `@font-face` rules of the set's active groups and sheets that
    /// have a family and a source, in cascade order (DESIGN.md, "Font
    /// faces"); at most `fonts::MAX_FONT_FACES`.
    pub fn font_faces(&self) -> &[fonts::FontFace] {
        &self.faces
    }

    /// How many active rules the font parser could not keep and
    /// the first omitted family.
    pub fn omitted_fonts(&self) -> (usize, Option<&str>) {
        (
            self.omitted,
            self.first_omitted.as_ref().map(fonts::FontFace::family),
        )
    }

    /// Capacity a rollback can leave unused in the set's own arrays.
    #[cfg(test)]
    pub(crate) fn spare_bytes(&self) -> usize {
        (self.rules.capacity() - self.rules.len()) * core::mem::size_of::<Rule>()
            + (self.faces.capacity() - self.faces.len()) * core::mem::size_of::<fonts::FontFace>()
            + self.index.spare_bytes()
    }

    /// One body for both slice forms; `at` yields each of `count` sheets.
    fn compile<'a>(
        count: usize,
        at: &dyn Fn(usize) -> Option<Sheet<'a>>,
        environment: &Environment,
        memory: &Budget,
        leave_out: bool,
    ) -> Result<(Self, Refused), Error> {
        environment.validate()?;
        if count > MAX_SHEETS {
            return Err(Error::Limit("MAX_SHEETS"));
        }
        // A sheet past its own bound is refused below, not counted here.
        let mut bytes = 0usize;
        for sheet in (0..count).filter_map(at) {
            let own = sheet.bytes();
            if own <= crate::MAX_INPUT_BYTES {
                bytes = bytes.saturating_add(own);
            }
        }
        if bytes > MAX_STYLE_BYTES {
            return Err(Error::Limit("MAX_STYLE_BYTES"));
        }
        let mut compiler = Compiler::new(environment, memory)?;
        let mut refused = Refused::new();
        for index in 0..count {
            let Some(sheet) = at(index) else {
                continue;
            };
            let mark = compiler.mark();
            // At most MAX_SHEETS, so within u16.
            compiler.sheet = u16::try_from(index).ok();
            match compiler.sheet(sheet, memory) {
                Ok(()) => {}
                // Only a limit within one sheet is its own; memory is the set's.
                Err(error @ Error::Limit(_)) if leave_out => {
                    // A total the sheets before it filled is the set's,
                    // unless the sheet alone meets a bound of its own.
                    let total = compiler.total;
                    compiler.rollback(mark);
                    let own = if total {
                        Compiler::new(environment, memory)?.alone(sheet, memory)?
                    } else {
                        Some(error)
                    };
                    let Some(own) = own else {
                        return Err(error);
                    };
                    refused.record(Refusal {
                        index,
                        origin: sheet.origin,
                        error: own,
                    })?;
                }
                Err(error) => return Err(error),
            }
        }
        compiler.layers.finish(
            &mut compiler.output.rules,
            &mut compiler.output.faces,
            memory,
        )?;
        compiler.output.index.finish();
        Ok((compiler.output, refused))
    }

    /// Parent styles must be computed first. None identifies the root, whose
    /// rem base is computed here. Descendants use the supplied root_font_size.
    pub fn compute<E: Element>(
        &self,
        element: &E,
        parent: Option<&ComputedStyle>,
        root_font_size: f64,
        inline: &str,
    ) -> Result<ComputedStyle, Error> {
        self.compute_with_stats(
            element,
            parent,
            root_font_size,
            inline,
            &mut ComputeStats::default(),
        )
    }

    /// Same semantics and bounds as compute; resets counters even on failure.
    pub fn compute_with_stats<E: Element>(
        &self,
        element: &E,
        parent: Option<&ComputedStyle>,
        root_font_size: f64,
        inline: &str,
        stats: &mut ComputeStats,
    ) -> Result<ComputedStyle, Error> {
        self.compute_with_stats_and_budget(
            element,
            parent,
            root_font_size,
            inline,
            stats,
            self.rules.budget(),
        )
    }
    pub fn compute_with_budget<E: Element>(
        &self,
        element: &E,
        parent: Option<&ComputedStyle>,
        root_font_size: f64,
        inline: &str,
        memory: &Budget,
    ) -> Result<ComputedStyle, Error> {
        self.compute_with_stats_and_budget(
            element,
            parent,
            root_font_size,
            inline,
            &mut ComputeStats::default(),
            memory,
        )
    }
    pub fn compute_with_stats_and_budget<E: Element>(
        &self,
        element: &E,
        parent: Option<&ComputedStyle>,
        root_font_size: f64,
        inline: &str,
        stats: &mut ComputeStats,
        memory: &Budget,
    ) -> Result<ComputedStyle, Error> {
        let mut work = Work::new(memory)?;
        let result = self.compute_inner(element, parent, root_font_size, inline, &mut work);
        work.stats.match_steps = work.budget.used();
        work.stats.match_bytes = work.budget.bytes();
        work.stats.substitution_components = work.substitution.components;
        work.stats.substitution_bytes = work.substitution.bytes;
        work.stats.custom_copies = work.substitution.copies;
        *stats = work.stats;
        result
    }

    /// Whether any compiled selector, including a logical argument,
    /// uses this state. Inspect once when installing a style set.
    pub fn uses_state(&self, state: crate::selectors::State) -> bool {
        self.rules
            .iter()
            .any(|rule| rule.selectors.uses_state(state))
    }

    /// Whether any rule selects a `pseudo`-element: without one, no
    /// element's `compute_pseudo` can answer a style.
    pub fn has_pseudo_rules(&self, pseudo: PseudoElement) -> bool {
        self.index.selects(Some(pseudo))
    }

    /// The style of `element`'s `pseudo`-element, whose originating
    /// element's computed style is `parent` (DESIGN.md,
    /// "Pseudo-elements"): None, computing nothing, when no rule declaring
    /// `content` selects it, as its `content` is then `normal` and it
    /// generates no box.
    pub fn compute_pseudo<E: Element>(
        &self,
        element: &E,
        pseudo: PseudoElement,
        parent: &ComputedStyle,
        root_font_size: f64,
    ) -> Result<Option<ComputedStyle>, Error> {
        self.compute_pseudo_with_stats_and_budget(
            element,
            pseudo,
            parent,
            root_font_size,
            &mut ComputeStats::default(),
            self.rules.budget(),
        )
    }

    /// `compute_pseudo` with the counters and budget of
    /// `compute_with_stats_and_budget`; a refusal is a refusal of the
    /// whole call, as there.
    pub fn compute_pseudo_with_stats_and_budget<E: Element>(
        &self,
        element: &E,
        pseudo: PseudoElement,
        parent: &ComputedStyle,
        root_font_size: f64,
        stats: &mut ComputeStats,
        memory: &Budget,
    ) -> Result<Option<ComputedStyle>, Error> {
        let mut work = Work::new(memory)?;
        let result = self.compute_for(
            element,
            Some(pseudo),
            Some(parent),
            root_font_size,
            "",
            &mut work,
        );
        work.stats.match_steps = work.budget.used();
        work.stats.match_bytes = work.budget.bytes();
        work.stats.substitution_components = work.substitution.components;
        work.stats.substitution_bytes = work.substitution.bytes;
        work.stats.custom_copies = work.substitution.copies;
        *stats = work.stats;
        result
    }

    fn compute_inner<E: Element>(
        &self,
        element: &E,
        parent: Option<&ComputedStyle>,
        root_font_size: f64,
        inline: &str,
        work: &mut Work,
    ) -> Result<ComputedStyle, Error> {
        self.compute_for(element, None, parent, root_font_size, inline, work)?
            .ok_or(Error::InvalidContext)
    }

    /// The style of `element`, or of its `target` pseudo-element: None
    /// only for a pseudo-element no rule declaring `content` selects.
    fn compute_for<E: Element>(
        &self,
        element: &E,
        target: Option<PseudoElement>,
        parent: Option<&ComputedStyle>,
        root_font_size: f64,
        inline: &str,
        work: &mut Work,
    ) -> Result<Option<ComputedStyle>, Error> {
        if !root_font_size.is_finite() || !(0.0..=MAX_ABSOLUTE_VALUE).contains(&root_font_size) {
            return Err(Error::InvalidContext);
        }
        let memory = work.substitution.memory.try_clone()?;
        #[cfg(not(test))]
        let candidates = self
            .index
            .candidates(element, target, &mut work.budget, &memory)?;
        #[cfg(test)]
        let candidates = if work.unindexed {
            {
                let mut all = td_alloc::BudgetVec::with_capacity(&memory, self.rules.len())?;
                for index in 0..self.rules.len() {
                    all.try_push(index)?;
                }
                all
            }
        } else {
            self.index
                .candidates(element, target, &mut work.budget, &memory)?
        };
        work.stats.candidate_rules = candidates.len();
        // A pseudo-element with no candidate, which on most pages is every
        // element's, builds nothing more.
        if target.is_some() && candidates.is_empty() {
            return Ok(None);
        }
        let mut winners = BudgetMap::new(&memory)?;
        // Custom declarations are sorted once rather than inserted one by
        // one: a map's shifting insertion is quadratic in descending names.
        let mut inline_custom = td_alloc::BudgetVec::new(&memory)?;
        let mut custom_candidates = td_alloc::BudgetVec::new(&memory)?;
        let mut order = 0usize;
        // Whether a matched rule declares `content`.
        let mut content = false;
        for index in candidates {
            let Some(rule) = self.rules.get(index) else {
                continue;
            };
            let specificity = rule
                .selectors
                .matches_with(element, target, &mut work.budget)?;
            if let Some(specificity) = specificity {
                work.stats.matched_rules += 1;
                work.stats.declarations = work
                    .stats
                    .declarations
                    .saturating_add(rule.declarations.len())
                    .saturating_add(rule.custom.len());
                for declaration in &rule.declarations {
                    content |= declaration.property == Property::Content;
                    choose(
                        &mut winners,
                        declaration,
                        rule.priority(declaration.important, specificity, order),
                    )?;
                    order += 1;
                }
                for declaration in &rule.custom {
                    custom_candidates.try_push((
                        declaration,
                        rule.priority(declaration.important, specificity, order),
                    ))?;
                    order += 1;
                }
            }
        }
        // A pseudo-element no rule declaring `content` selects keeps the
        // initial `normal`, as `content` does not inherit, and generates
        // nothing: its style is not computed. So `*::before { box-sizing:
        // border-box }`, a common reset, costs each element a match, not
        // a cascade.
        if target.is_some() && !content {
            return Ok(None);
        }
        let inline = syntax::parse_declarations_with_budget(inline, &memory)?;
        let mut count = 0usize;
        for declaration in inline.value() {
            if let Some(custom) = variables::parse(declaration, &memory)? {
                if count == MAX_DECLARATIONS {
                    return Err(Error::Limit("MAX_DECLARATIONS"));
                }
                count += 1;
                work.stats.declarations = work.stats.declarations.saturating_add(1);
                let priority = Priority {
                    rank: Origin::Author.rank(custom.important),
                    inline: true,
                    layer: 0,
                    specificity: Specificity::default(),
                    order,
                };
                inline_custom.try_push((custom, priority))?;
                order += 1;
                continue;
            }
            for value in values::parse_declaration(declaration, None, &memory)? {
                if count == MAX_DECLARATIONS {
                    return Err(Error::Limit("MAX_DECLARATIONS"));
                }
                count += 1;
                work.stats.declarations = work.stats.declarations.saturating_add(1);
                choose(
                    &mut winners,
                    &value,
                    Priority {
                        rank: Origin::Author.rank(value.important),
                        inline: true,
                        layer: 0,
                        specificity: Specificity::default(),
                        order,
                    },
                )?;
                order += 1;
            }
        }
        for (declaration, priority) in inline_custom.iter() {
            custom_candidates.try_push((declaration, *priority))?;
        }
        work.stats.custom_declarations = custom_candidates.len();
        custom_candidates.sort_unstable_by(|(a, x), (b, y)| a.name.cmp(&b.name).then(x.cmp(y)));
        // Each name's last candidate has the highest priority and wins.
        let mut custom_local = BudgetMap::new(&memory)?;
        let mut winners_of = custom_candidates.iter().peekable();
        while let Some((declaration, _)) = winners_of.next() {
            if winners_of
                .peek()
                .is_some_and(|(next, _)| next.name == declaration.name)
            {
                continue;
            }
            if custom_local.len() == variables::MAX_CUSTOM_PROPERTIES {
                return Err(Error::Limit("MAX_CUSTOM_PROPERTIES"));
            }
            custom_local.try_insert(
                declaration.name.try_clone()?,
                declaration.value.try_clone()?,
            )?;
        }
        work.stats.local_custom_properties = custom_local.len();
        let custom = variables::compute(
            custom_local,
            parent.map(|p| &p.custom),
            &mut work.substitution,
        )?;
        let common = Property::common_roster();
        let mut style = ComputedStyle {
            custom,
            values: td_alloc::BudgetMap::with_capacity(&memory, common.len())?,
            rare: self.rare.try_clone()?,
        };
        // Dependency order: font size, then color, then all remaining
        // common values; the rare ones, which none depends on, after.
        let properties = [Property::FontSize, Property::Color].into_iter().chain(
            common
                .iter()
                .copied()
                .filter(|p| !matches!(p, Property::FontSize | Property::Color)),
        );
        // The style's own font size and color, once computed: what
        // style.font_size() and style.color() would answer, without a
        // search of the incomplete map for every property. Before them
        // they hold those accessors' defaults: font-size, computed first,
        // takes no color, and color, second, resolves `currentcolor` from
        // its parent; both match the accessors on a map lacking them.
        let (mut font_size, mut color) = (16.0, values::Color::BLACK);
        for property in properties {
            let specified = winners
                .get(&property)
                .map(|winner: &Winner| &winner.value)
                .unwrap_or(&Specified::Unset);
            let resolved = values::resolve_pending(
                property,
                specified,
                &style.custom,
                &mut work.substitution,
                &mut work.stats.grid_items,
            )?;
            let specified = resolved.as_ref().unwrap_or(specified);
            work.stats.grid_items = work.stats.grid_items.saturating_add(specified.color_work());
            if let Specified::Comparison(terms) = specified {
                work.stats.grid_items = work.stats.grid_items.saturating_add(terms.work());
            }
            let value = values::compute_value(
                property,
                specified,
                parent,
                font_size,
                color,
                values::Root {
                    font_size: if parent.is_none() {
                        font_size
                    } else {
                        root_font_size
                    },
                    viewport: self.viewport,
                },
                &memory,
            )?;
            match (property, &value) {
                (Property::FontSize, values::ComputedValue::Length(values::Length::Px(px))) => {
                    font_size = *px;
                }
                (Property::Color, values::ComputedValue::Color(c)) => color = *c,
                _ => {}
            }
            style.values.try_insert(property, value)?;
        }
        // Only the rare longhands a declaration won, which sort last; the
        // shared initial group stands for the rest, and is copied once,
        // when a value first differs from it.
        let root_font_size = if parent.is_none() {
            font_size
        } else {
            root_font_size
        };
        let mut rare: Option<values::Rare> = None;
        let legacy = values::legacy_justify(parent, &self.rare);
        let mut justify = false;
        for (property, winner) in winners.iter().rev() {
            let Some(slot) = property.rare() else {
                break;
            };
            let resolved = values::resolve_pending(
                *property,
                &winner.value,
                &style.custom,
                &mut work.substitution,
                &mut work.stats.grid_items,
            )?;
            let specified = resolved.as_ref().unwrap_or(&winner.value);
            work.stats.grid_items = work.stats.grid_items.saturating_add(specified.color_work());
            if let Specified::Comparison(terms) = specified {
                work.stats.grid_items = work.stats.grid_items.saturating_add(terms.work());
            }
            // A font-relative list computes per element, an item each.
            if let Specified::Tracks(list) = specified {
                work.stats.grid_items = work.stats.grid_items.saturating_add(list.items().len());
            }
            // So does a background image reading its element, a unit a
            // component it reads again.
            if let Specified::Images(written) = specified {
                work.stats.grid_items = work.stats.grid_items.saturating_add(written.weight());
            }
            if let Specified::Placed(written) = specified {
                work.stats.grid_items = work.stats.grid_items.saturating_add(written.weight());
            }
            let mut value = values::compute_value(
                *property,
                specified,
                parent,
                font_size,
                color,
                values::Root {
                    font_size: root_font_size,
                    viewport: self.viewport,
                },
                &memory,
            )?;
            if *property == Property::JustifyItems {
                justify = true;
                value = values::justify_items(specified, value, legacy);
            }
            if rare.is_none() {
                if style.rare.values.get(slot).is_some_and(|v| v.same(&value)) {
                    continue;
                }
                rare = Some(style.rare.try_copy()?);
            }
            if let Some(group) = rare.as_mut() {
                group.write(slot, value)?;
            }
        }
        // An unset `justify-items` takes its parent's legacy position.
        if let (Some(word), false, Some(slot)) = (legacy, justify, Property::JustifyItems.rare()) {
            if rare.is_none() {
                rare = Some(style.rare.try_copy()?);
            }
            if let Some(group) = rare.as_mut() {
                group.write(slot, values::ComputedValue::Keyword(word))?;
            }
        }
        if let Some(rare) = rare {
            style.rare = BudgetShared::new(&memory, rare)?;
        }
        values::finish(&mut style, parent)?;
        // An element the host lays as an inline-block where it is
        // inline, after blockification left it so. Its pseudo-elements
        // are not it: an inline `::before` stays inline.
        let inline = matches!(
            style.get(Property::Display),
            Some(values::ComputedValue::Keyword("inline"))
        );
        if target.is_none() && inline && element.inline_as_block() {
            style.set(
                Property::Display,
                values::ComputedValue::Keyword("inline-block"),
            )?;
        }
        Ok(Some(style))
    }
}

#[derive(Clone, Copy)]
struct Mark {
    rules: usize,
    index: index::Mark,
    declarations: usize,
    walked: usize,
    faces: usize,
    omitted: usize,
    layers: (usize, usize),
}

#[derive(Clone, Copy)]
struct Context {
    origin: Origin,
    layer: u32,
    depth: usize,
    active: bool,
}
impl Context {
    fn child(mut self) -> Result<Self, Error> {
        if self.depth == MAX_GROUP_DEPTH {
            return Err(Error::Limit("MAX_GROUP_DEPTH"));
        }
        self.depth += 1;
        Ok(self)
    }
}

struct Compiler<'a> {
    output: StyleSet,
    layers: layers::Layers,
    declarations: usize,
    walked: usize,
    environment: &'a Environment,
    /// Set when a set-wide total, not the sheet, refused.
    total: bool,
    /// The index of the sheet being compiled, which its declarations
    /// carry for the URLs in them.
    sheet: Option<u16>,
}
impl<'a> Compiler<'a> {
    fn new(environment: &'a Environment, memory: &Budget) -> Result<Self, Error> {
        Ok(Self {
            layers: layers::Layers::new(memory)?,
            output: StyleSet {
                rules: BudgetVec::new(memory)?,
                index: index::RuleIndex::new(memory)?,
                rare: BudgetShared::new(memory, values::Rare::initial()?)?,
                viewport: values::Viewport {
                    width: environment.width,
                    height: environment.height,
                },
                faces: BudgetVec::new(memory)?,
                omitted: 0,
                first_omitted: None,
            },
            declarations: 0,
            walked: 0,
            environment,
            total: false,
            sheet: None,
        })
    }

    fn exceeded(&mut self, total: &'static str) -> Error {
        self.total = true;
        Error::Limit(total)
    }

    fn mark(&self) -> Mark {
        Mark {
            rules: self.output.rules.len(),
            index: self.output.index.mark(),
            declarations: self.declarations,
            walked: self.walked,
            faces: self.output.faces.len(),
            omitted: self.output.omitted,
            layers: self.layers.mark(),
        }
    }
    /// Forget a refused sheet: everything it added, nothing before it.
    fn rollback(&mut self, mark: Mark) {
        self.output.rules.truncate(mark.rules);
        self.output.index.rollback(mark.index);
        self.output.faces.truncate(mark.faces);
        self.output.omitted = mark.omitted;
        if mark.omitted == 0 {
            self.output.first_omitted = None;
        }
        self.layers.rollback(mark.layers, mark.faces);
        self.declarations = mark.declarations;
        self.walked = mark.walked;
        self.total = false;
    }

    /// The per-sheet bound `sheet` meets compiled alone, from empty totals;
    /// None when it compiles, or alone exceeds a set-wide total. Its storage
    /// is charged to the same budget and dropped on return.
    fn alone(mut self, sheet: Sheet<'_>, memory: &Budget) -> Result<Option<Error>, Error> {
        match self.sheet(sheet, memory) {
            Ok(()) => Ok(None),
            Err(error @ Error::Limit(_)) => Ok((!self.total).then_some(error)),
            Err(error) => Err(error),
        }
    }

    /// A sheet's media conditions act as enclosing @media groups would,
    /// without a group level, and cannot be closed by the sheet's text.
    /// Every list is evaluated, so its bounds hold whatever the others say.
    fn sheet(&mut self, sheet: Sheet<'_>, memory: &Budget) -> Result<(), Error> {
        if sheet.bytes() > crate::MAX_INPUT_BYTES {
            return Err(Error::Limit("MAX_INPUT_BYTES"));
        }
        let mut active = true;
        for list in sheet.media {
            let list = syntax::components(list, memory, syntax::Bom::Keep)?;
            active &= conditions::media(list.value(), self.environment, memory)?;
        }
        let layer = if active {
            self.layers
                .imports(sheet.origin, sheet.number, sheet.imports, memory)?
        } else {
            layers::ROOT
        };
        self.add(
            syntax::parse_stylesheet_with_budget(sheet.source, memory)?.into_inner(),
            Context {
                origin: sheet.origin,
                layer,
                depth: 0,
                active,
            },
        )
    }

    /// Preserve one omitted name for diagnostics past the CSS limit.
    fn face(
        &mut self,
        rule: &syntax::Rule,
        origin: Origin,
        layer: u32,
        memory: &Budget,
    ) -> Result<(), Error> {
        let Some(block) = &rule.block else {
            return Ok(());
        };
        if let Some(face) = fonts::face(&rule.prelude, block, self.sheet, memory)? {
            if self.output.faces.len() == fonts::MAX_FONT_FACES {
                if self.output.omitted == 0 {
                    self.output.first_omitted = Some(face);
                }
                self.output.omitted += 1;
                return Ok(());
            }
            self.layers.faces.try_push((origin.rank(false), layer))?;
            self.output.faces.try_push(face)?;
        }
        Ok(())
    }

    fn visit(&mut self) -> Result<(), Error> {
        if self.walked == MAX_GROUP_RULES {
            return Err(self.exceeded("MAX_GROUP_RULES"));
        }
        self.walked += 1;
        Ok(())
    }

    fn group(
        &mut self,
        context: Context,
        name: &str,
        prelude: &[syntax::Component],
        statement: bool,
    ) -> Result<Option<Context>, Error> {
        let memory = self.output.rules.budget();
        let mut inner = context;
        let condition = if name.eq_ignore_ascii_case("layer") {
            let Some(layer) = self.layers.declare(
                context.origin,
                context.layer,
                prelude,
                statement,
                context.active,
            )?
            else {
                return Ok(None);
            };
            inner.layer = layer;
            true
        } else if name.eq_ignore_ascii_case("media") {
            conditions::media(prelude, self.environment, memory)?
        } else if name.eq_ignore_ascii_case("supports") {
            conditions::supports(prelude, memory)?
        } else {
            return Ok(None);
        };
        if statement {
            return Ok(None);
        }
        inner.active &= condition;
        Ok(Some(inner.child()?))
    }

    fn add(&mut self, rules: BudgetVec<syntax::Rule>, context: Context) -> Result<(), Error> {
        let memory = self.output.rules.budget().try_clone()?;
        let mut header = layers::Header::default();
        let Context {
            origin,
            layer,
            depth,
            active,
        } = context;
        for rule in rules {
            self.visit()?;
            if active && depth == 0 && self.layers.at_import(origin, &mut header, &rule) {
                self.layers
                    .import_rule(origin, layer, &rule, self.environment, &memory)?;
            } else if let Some(name) = &rule.name {
                if active && name.eq_ignore_ascii_case("font-face") {
                    self.face(&rule, origin, layer, &memory)?;
                } else if let Some(inner) =
                    self.group(context, name, &rule.prelude, rule.block.is_none())?
                {
                    if let Some(block) = rule.block {
                        self.add(syntax::rule_list(block, 0, false)?.into_inner(), inner)?;
                    }
                }
            } else if let Some(block) = rule.block() {
                self.qualified(context, &rule.prelude, block, None)?;
            }
        }
        Ok(())
    }

    fn qualified(
        &mut self,
        context: Context,
        prelude: &[syntax::Component],
        body: &[syntax::Component],
        parent: Option<&BudgetShared<SelectorList>>,
    ) -> Result<(), Error> {
        if !context.active {
            return self.style(context, body, None);
        }
        let memory = self.output.rules.budget();
        let selectors = match SelectorList::for_rule(prelude, parent, memory) {
            Ok(s) if !s.is_empty() => BudgetShared::new(memory, s)?,
            Ok(_) | Err(Error::InvalidSelector) => return Ok(()),
            Err(e) => return Err(e),
        };
        self.style(context, body, Some(&selectors))
    }

    // Keep declaration runs on either side of a child in cascade order.
    // A nested group inherits the exact selector list (including pseudos).
    fn style(
        &mut self,
        context: Context,
        mut body: &[syntax::Component],
        selectors: Option<&BudgetShared<SelectorList>>,
    ) -> Result<(), Error> {
        let mut children = 0;
        let mut count = 0;
        loop {
            let (run, next) = syntax::style_run(&mut body)?;
            if context.active && (!syntax::trim(run).is_empty() || children == 0 && next.is_none())
            {
                let declarations = syntax::declarations(run, self.output.rules.budget())?;
                count += declarations.value().len();
                if count > MAX_DECLARATIONS {
                    return Err(Error::Limit("MAX_DECLARATIONS"));
                }
                self.emit(
                    context,
                    selectors.ok_or(Error::InvalidContext)?,
                    declarations.value(),
                )?;
            }
            let Some(rule) = next else {
                return Ok(());
            };
            if children == crate::MAX_RULES {
                return Err(Error::Limit("MAX_RULES"));
            }
            children += 1;
            self.visit()?;
            if let Some(name) = rule.name {
                if let Some(inner) =
                    self.group(context, name, rule.prelude, rule.block.is_none())?
                {
                    if let Some(block) = rule.block {
                        self.style(inner, block, selectors)?;
                    }
                }
            } else if let Some(block) = rule.block {
                self.qualified(context.child()?, rule.prelude, block, selectors)?;
            }
        }
    }

    fn emit(
        &mut self,
        context: Context,
        selectors: &BudgetShared<SelectorList>,
        input: &[syntax::Declaration],
    ) -> Result<(), Error> {
        let Context { origin, layer, .. } = context;
        let memory = self.output.rules.budget().try_clone()?;
        let mut declarations = BudgetVec::new(&memory)?;
        let mut custom = BudgetVec::new(&memory)?;
        for declaration in input {
            if let Some(value) = variables::parse(declaration, &memory)? {
                if self.declarations == MAX_COMPILED_DECLARATIONS {
                    return Err(self.exceeded("MAX_COMPILED_DECLARATIONS"));
                }
                self.declarations += 1;
                custom.try_push(value)?;
                continue;
            }
            for value in values::parse_declaration(declaration, self.sheet, &memory)? {
                if self.declarations == MAX_COMPILED_DECLARATIONS {
                    return Err(self.exceeded("MAX_COMPILED_DECLARATIONS"));
                }
                self.declarations += 1;
                declarations.try_push(value)?;
            }
        }
        if self.output.rules.len() == MAX_COMPILED_RULES {
            return Err(self.exceeded("MAX_COMPILED_RULES"));
        }
        if let Err(error) = self
            .output
            .index
            .admit_rule(self.output.rules.len(), selectors)
        {
            self.total = true;
            return Err(error);
        }
        self.output.rules.try_push(Rule {
            selectors: selectors.try_clone()?,
            declarations,
            custom,
            origin,
            layer,
        })?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Priority {
    rank: u8,
    inline: bool,
    layer: u32,
    specificity: Specificity,
    order: usize,
}

struct Winner {
    priority: Priority,
    value: Specified,
}

fn choose(
    winners: &mut BudgetMap<Property, Winner>,
    declaration: &ValueDeclaration,
    priority: Priority,
) -> Result<(), Error> {
    if winners
        .get(&declaration.property)
        .is_none_or(|winner| priority >= winner.priority)
    {
        winners.try_insert(
            declaration.property,
            Winner {
                priority,
                value: declaration.value.try_clone()?,
            },
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod sheet_tests;
#[cfg(test)]
mod tests;
// Inline so its generated fixtures stay outside the scanned test file.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod winner_tests {
    use super::*;
    use crate::test_tree::{tree, Handle};

    /// An element the host lays as an inline-block (HTML's `button`)
    /// computes `display: inline` as `inline-block`, a page's `all:
    /// unset` among the ways to it; its other displays, a floated one's
    /// blockification, and any other element's `inline` are kept.
    #[test]
    fn a_button_laid_inline_is_an_inline_block() {
        let mut nodes = tree();
        nodes[3].tag = "button";
        let display = |nodes: &[crate::test_tree::Node], css: &str, inline: &str| {
            let set = StyleSet::new(&[(Origin::Author, css)]).unwrap();
            let style = set
                .compute(&Handle { nodes, index: 3 }, None, 16.0, inline)
                .unwrap();
            match style.get(Property::Display) {
                Some(values::ComputedValue::Keyword(k)) => *k,
                _ => "",
            }
        };
        let parent = |nodes: &[crate::test_tree::Node], css: &str| {
            let set = StyleSet::new(&[(Origin::Author, css)]).unwrap();
            let body = set
                .compute(&Handle { nodes, index: 1 }, None, 16.0, "")
                .unwrap();
            let style = set
                .compute(&Handle { nodes, index: 3 }, Some(&body), 16.0, "")
                .unwrap();
            match style.get(Property::Display) {
                Some(values::ComputedValue::Keyword(k)) => *k,
                _ => "",
            }
        };
        assert_eq!(parent(&nodes, "button{all:unset}"), "inline-block");
        assert_eq!(parent(&nodes, "button{display:inline}"), "inline-block");
        assert_eq!(parent(&nodes, ""), "inline-block", "unstyled");
        for kept in ["block", "none", "flex", "inline-flex"] {
            let css = format!("button{{display:{kept}}}");
            assert_eq!(parent(&nodes, &css), kept);
        }
        assert_eq!(parent(&nodes, "button{display:inline;float:left}"), "block");
        assert_eq!(display(&nodes, "", "display:inline"), "block", "the root");
        // A pseudo-element of a button is not the button: an inline one
        // stays inline.
        let set = StyleSet::new(&[(
            Origin::Author,
            "button::before{content:'a';display:inline} button::after{content:'b'}",
        )])
        .unwrap();
        let [body, button] = [1, 3].map(|index| Handle {
            nodes: &nodes,
            index,
        });
        let body = set.compute(&body, None, 16.0, "").unwrap();
        let own = set.compute(&button, Some(&body), 16.0, "").unwrap();
        assert_eq!(
            own.get(Property::Display),
            Some(&values::ComputedValue::Keyword("inline-block"))
        );
        for pseudo in [PseudoElement::Before, PseudoElement::After] {
            let style = set
                .compute_pseudo(&button, pseudo, &own, 16.0)
                .unwrap()
                .unwrap();
            assert_eq!(
                style.get(Property::Display),
                Some(&values::ComputedValue::Keyword("inline")),
                "{pseudo:?}"
            );
        }
        nodes[3].html = false;
        assert_eq!(parent(&nodes, "button{display:inline}"), "inline");
        nodes[3].html = true;
        nodes[3].tag = "span";
        assert_eq!(parent(&nodes, "span{display:inline}"), "inline");
    }

    #[test]
    fn custom_winners_are_sorted_once_and_attribute_scans_are_charged() {
        let nodes = tree();
        let element = Handle {
            nodes: &nodes,
            index: 3,
        };
        // Descending names, repeated: each name's highest-priority one wins.
        let css = "p{--c:red;--b:red;--a:red}p{--c:blue;--a:lime}p{--c:navy!important}";
        let set = StyleSet::new(&[(Origin::Author, css)]).unwrap();
        let mut stats = ComputeStats::default();
        let style = set
            .compute_with_stats(&element, None, 16.0, "--b:teal;--c:aqua", &mut stats)
            .unwrap();
        assert_eq!(stats.custom_declarations, 8);
        assert_eq!(stats.local_custom_properties, 3);
        for (name, value) in [("--a", "lime"), ("--b", "teal"), ("--c", "navy")] {
            let tokens = style.custom_property(name).unwrap();
            assert_eq!(
                syntax::trim(tokens).first().and_then(|c| c.ident()),
                Some(value)
            );
        }
        // A lookup pays for the attributes it compares, a step for every four.
        let steps = |attrs: Vec<(&'static str, String)>, css: &str| {
            let mut nodes = tree();
            nodes[3].attrs = attrs;
            let set = StyleSet::new(&[(Origin::Author, css)]).unwrap();
            let mut stats = ComputeStats::default();
            set.compute_with_stats(
                &Handle {
                    nodes: &nodes,
                    index: 3,
                },
                None,
                16.0,
                "",
                &mut stats,
            )
            .unwrap();
            stats.match_steps
        };
        let many: Vec<_> = (0..256)
            .map(|i| {
                (
                    &*Box::leak(format!("x{i:03}").into_boxed_str()),
                    String::new(),
                )
            })
            .collect();
        assert_eq!(
            steps(many, "[x255]{color:red}")
                - steps(vec![("x255", String::new())], "[x255]{color:red}"),
            64
        );
        // A case-folded substring search pays for its bytes again.
        let long = || vec![("t", "a".repeat(100))];
        assert_eq!(
            steps(long(), "[t*=zz i]{color:red}") - steps(long(), "[t*=zz]{color:red}"),
            25
        );
        // `:link` pays only where the caller compares attributes for it.
        let link = |tag: &'static str, attrs: Vec<(&'static str, String)>| {
            let mut nodes = tree();
            nodes[3].tag = tag;
            nodes[3].attrs = attrs;
            let set = StyleSet::new(&[(Origin::Author, ":link{color:red}")]).unwrap();
            let mut stats = ComputeStats::default();
            set.compute_with_stats(
                &Handle {
                    nodes: &nodes,
                    index: 3,
                },
                None,
                16.0,
                "",
                &mut stats,
            )
            .unwrap();
            stats.match_steps
        };
        let wide = || {
            (0..256)
                .map(|i| {
                    (
                        &*Box::leak(format!("y{i:03}").into_boxed_str()),
                        String::new(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(link("p", wide()), link("p", Vec::new()));
        assert_eq!(link("a", wide()) - link("a", Vec::new()), 64);
    }
}
// Inline, as above, so its built fixtures stay outside the scanned file.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod pseudo_tests {
    use super::*;
    use crate::selectors::PseudoElement::{After, Before};
    use crate::test_tree::{tree, Handle};
    use crate::values::{Color, ComputedValue as V, ContentItem, Length};
    use crate::values::{MAX_CONTENT_BYTES, MAX_CONTENT_ITEMS};

    fn rgb(red: u8, blue: u8) -> V {
        V::Color(Color {
            red,
            green: 0,
            blue,
            alpha: 255,
        })
    }

    /// A pseudo-element's style cascades the rules selecting it alone,
    /// and inherits from its originating element's style; with no rule
    /// selecting it there is no style, and its candidates come from
    /// buckets of its own.
    #[test]
    fn pseudo_elements_cascade_their_own_rules_and_inherit_from_their_element() {
        let nodes = tree();
        let p = Handle {
            nodes: &nodes,
            index: 3,
        };
        let css = "p { color:red; font-size:20px; display:flex } \
                   .hot::before { color:blue; content:'a' } \
                   p::before { color:red; margin-left:1em } \
                   #target::after { content:'z' } p::after { color:blue }";
        let set = StyleSet::new(&[(Origin::Author, css)]).unwrap();
        assert!(set.has_pseudo_rules(Before) && set.has_pseudo_rules(After));
        let root = ComputedStyle::new(&crate::memory().unwrap()).unwrap();
        let mut stats = ComputeStats::default();
        let own = set
            .compute_with_stats(&p, Some(&root), 16.0, "", &mut stats)
            .unwrap();
        // Only `p` is gathered for the element itself.
        assert_eq!((stats.candidate_rules, stats.matched_rules), (1, 1));
        assert_eq!(own.get(Property::Color), Some(&rgb(255, 0)));
        let memory = crate::memory().unwrap();
        let before = set
            .compute_pseudo_with_stats_and_budget(&p, Before, &own, 16.0, &mut stats, &memory)
            .unwrap()
            .unwrap();
        assert_eq!((stats.candidate_rules, stats.matched_rules), (2, 2));
        // `.hot::before` (0,1,2) outranks `p::before` (0,0,2).
        assert_eq!(before.get(Property::Color), Some(&rgb(0, 255)));
        // Inherited from the `p`, and its em is its own size, the `p`'s.
        assert_eq!(before.font_size(), 20.0);
        assert_eq!(
            before.get(Property::MarginLeft),
            Some(&V::Length(Length::Px(20.0)))
        );
        // A child of a flex container is blockified, a pseudo-element too.
        assert_eq!(before.get(Property::Display), Some(&V::Keyword("block")));
        let Some(V::Content(content)) = before.get(Property::Content) else {
            panic!("{:?}", before.get(Property::Content));
        };
        assert!(matches!(content.items(), [ContentItem::Text(t)] if &**t == "a"));
        // Only `p::after { color:blue }` selects the `p`'s ::after, and it
        // declares no `content`: nothing is computed.
        let after = set
            .compute_pseudo_with_stats_and_budget(&p, After, &own, 16.0, &mut stats, &memory)
            .unwrap();
        assert!(after.is_none());
        assert_eq!((stats.candidate_rules, stats.matched_rules), (1, 1));
        assert_eq!(own.get(Property::Content), Some(&V::Keyword("normal")));
        let plain =
            StyleSet::new(&[(Origin::Author, "p { content:'a' } p:hover { color:red }")]).unwrap();
        assert!(!plain.has_pseudo_rules(Before) && !plain.has_pseudo_rules(After));
        let only_after = StyleSet::new(&[(Origin::Author, "p:after { content:'a' }")]).unwrap();
        assert!(!only_after.has_pseudo_rules(Before) && only_after.has_pseudo_rules(After));
    }

    #[test]
    fn dynamic_selector_dependencies_include_logical_arguments() {
        use crate::selectors::State;
        let set = StyleSet::new(&[(
            Origin::Author,
            "a:not(:where(:hover,:target,:popover-open))::before{content:'a'} @media print{p:focus{color:red}}",
        )])
        .unwrap();
        assert!(set.uses_state(State::Hover));
        assert!(set.uses_state(State::Target));
        assert!(set.uses_state(State::PopoverOpen));
        assert!(!set.uses_state(State::Focus));
        assert!(!set.uses_state(State::FocusVisible));
    }

    /// Every positioning scheme computes, on an element and on a
    /// pseudo-element alike, through a rule, an inline style and a
    /// `var()`, and `@supports` says so.
    #[test]
    fn every_positioning_scheme_computes_for_elements_and_pseudo_elements() {
        let nodes = tree();
        let p = Handle {
            nodes: &nodes,
            index: 3,
        };
        let css = "p { position:relative } p { position:absolute } \
                   p::before { content:'a'; position:fixed } \
                   p::after { content:'b'; position:relative; position:STICKY }";
        let set = StyleSet::new(&[(Origin::Author, css)]).unwrap();
        let position = |style: &ComputedStyle| {
            style
                .get(Property::Position)
                .map(|v| v.try_clone().unwrap())
        };
        let own = set.compute(&p, None, 16.0, "").unwrap();
        assert_eq!(position(&own), Some(V::Keyword("absolute")));
        let inline = set.compute(&p, None, 16.0, "position:fixed").unwrap();
        assert_eq!(position(&inline), Some(V::Keyword("fixed")));
        let pending = set
            .compute(&p, None, 16.0, "--p:sticky; position:var(--p)")
            .unwrap();
        assert_eq!(position(&pending), Some(V::Keyword("sticky")));
        let bad = set
            .compute(&p, None, 16.0, "position:static; position:floating")
            .unwrap();
        assert_eq!(position(&bad), Some(V::Keyword("static")));
        for (pseudo, want) in [(Before, "fixed"), (After, "sticky")] {
            let style = set.compute_pseudo(&p, pseudo, &own, 16.0).unwrap().unwrap();
            assert_eq!(position(&style), Some(V::Keyword(want)));
        }
        for (query, want) in [
            ("(position: absolute)", true),
            ("(position: fixed)", true),
            ("(position: sticky)", true),
            ("(position: relative)", true),
            ("(position: floating)", false),
            ("(inset: 0)", true),
            ("(z-index: 2)", true),
            ("(z-index: 2.5)", false),
        ] {
            assert_eq!(
                crate::conditions::supports_matches(query),
                Ok(want),
                "{query}"
            );
        }
    }

    /// `content` is `normal`, `none` or strings, with an optional `/` and
    /// alternative text that is checked and dropped; it does not inherit.
    #[test]
    fn content_takes_strings_with_bounds_and_does_not_inherit() {
        let nodes = tree();
        let at = |index| Handle {
            nodes: &nodes,
            index,
        };
        let texts = |value: &str| -> Vec<String> {
            let set =
                StyleSet::new(&[(Origin::Author, &format!("p {{ content: {value} }}"))]).unwrap();
            let style = set.compute(&at(3), None, 16.0, "").unwrap();
            match style.get(Property::Content) {
                Some(V::Content(content)) => content
                    .items()
                    .iter()
                    .map(|item| match item {
                        ContentItem::Text(t) => t.to_string(),
                        ContentItem::Attr(n) => format!("attr({})", n.as_str()),
                        other => format!("{other:?}"),
                    })
                    .collect(),
                Some(V::Keyword(word)) => vec![format!("<{word}>")],
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(texts("none"), ["<none>"]);
        assert_eq!(texts("NORMAL"), ["<normal>"]);
        assert_eq!(texts("'a' \"b\"'c'"), ["a", "b", "c"]);
        assert_eq!(texts("'★' / 'star'"), ["★"]);
        // An escape takes one white space after it, as anywhere.
        assert_eq!(texts("'\\2014  x'"), ["\u{2014} x"]);
        // Attributes, their names folded as HTML's are, and the quotes.
        assert_eq!(
            texts("'(' ATTR( Data-X ) ')' / attr(title)"),
            ["(", "attr(data-x)", ")"]
        );
        assert_eq!(
            texts("open-quote Close-Quote no-open-quote no-close-quote"),
            ["OpenQuote", "CloseQuote", "NoOpenQuote", "NoCloseQuote"]
        );
        // Invalid, so the initial `normal` stands.
        for invalid in [
            "a",
            "'a' b",
            "'a' / b",
            "'a' / ",
            "/ 'a'",
            "'a' / 'b' / 'c'",
            "none 'a'",
            "url(x.png)",
            "counter(x)",
            "attr()",
            "attr(a b)",
            "attr(a, 'x')",
            "attr('a')",
            "attr(1)",
            "quote",
            "'a' / open-quote",
            "",
        ] {
            assert_eq!(texts(invalid), ["<normal>"], "{invalid}");
        }
        let many = vec!["'x'"; MAX_CONTENT_ITEMS].join(" ");
        assert_eq!(texts(&many).len(), MAX_CONTENT_ITEMS);
        assert_eq!(texts(&format!("{many} 'x'")), ["<normal>"]);
        let long = "y".repeat(MAX_CONTENT_BYTES / 2);
        assert_eq!(texts(&format!("'{long}' '{long}'")).len(), 2);
        assert_eq!(texts(&format!("'{long}' '{long}' 'y'")), ["<normal>"]);
        // Not inherited: a child keeps `normal` unless it says `inherit`.
        let set = StyleSet::new(&[(Origin::Author, "div { content:'d' }")]).unwrap();
        let div = set.compute(&at(2), None, 16.0, "").unwrap();
        assert!(matches!(div.get(Property::Content), Some(V::Content(_))));
        let p = set.compute(&at(3), Some(&div), 16.0, "").unwrap();
        assert_eq!(p.get(Property::Content), Some(&V::Keyword("normal")));
        let p = set
            .compute(&at(3), Some(&div), 16.0, "content:inherit")
            .unwrap();
        assert_eq!(p.get(Property::Content), div.get(Property::Content));
    }
}
