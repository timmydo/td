//! HTML selector parsing, specificity and budgeted matching.
use crate::syntax::Text;
use crate::syntax::{self, Component, Number, Token};
use crate::Error;
use td_alloc::{Budget, BudgetShared, BudgetVec};

pub const MAX_SELECTORS: usize = 256;
pub const MAX_SELECTOR_PARTS: usize = 1024;
pub const MAX_SELECTOR_DEPTH: usize = 8;
pub const MAX_COMPOUNDS: usize = 64;
pub const MAX_MATCH_STEPS: usize = 150_000;
const MAX_HAS_CANDIDATES: usize = 32_768;
pub const MAX_ELEMENT_BYTES: usize = 65_536;
pub const MAX_NTH_COEFFICIENT: i64 = 1_000_000_000;

/// Caller-reported interaction state. Browsing history is deliberately absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Hover,
    Active,
    FocusWithin,
    PlaceholderShown,
    Focus,
    FocusVisible,
    Target,
    Checked,
    PopoverOpen,
}

/// A cheap handle into a stable HTML tree. Siblings and children are elements
/// only.
pub trait Element: Copy {
    fn tag_name(&self) -> &str;
    /// The attribute named `name`, as a selector wrote it: an HTML
    /// element's matched ASCII case-insensitively, another's exactly
    /// (Selectors 4 §6.1, HTML "Case-sensitivity of selectors").
    fn attribute(&self, name: &str) -> Option<&str>;
    /// Equal keys must have the same class attribute throughout one
    /// style computation. None skips the class filter.
    fn class_key(&self) -> Option<usize> {
        None
    }
    /// How many attributes one `attribute` lookup may compare; every lookup
    /// is charged for them, a step per `ATTRIBUTES_PER_STEP`.
    fn attribute_count(&self) -> usize {
        0
    }
    /// How many attributes one `is_link` call may compare, charged the same
    /// way; zero where it compares none.
    fn link_attribute_count(&self) -> usize {
        0
    }
    fn parent(&self) -> Option<Self>;
    /// The document element. A detached tree can have no document element.
    fn is_root(&self) -> bool {
        self.parent().is_none()
    }
    /// A query's fixed scoping element, by default the document element.
    fn is_scope(&self) -> bool {
        self.is_root()
    }
    fn previous_sibling(&self) -> Option<Self>;
    fn next_sibling(&self) -> Option<Self>;
    /// Its place among its siblings, itself included and counted from
    /// one: from the last with `reverse`, among those of its type alone
    /// with `of_type`. None, the default, has the sibling links walked.
    fn place(&self, _reverse: bool, _of_type: bool) -> Option<u32> {
        None
    }
    fn first_child(&self) -> Option<Self>;
    /// Any nonempty text child (including whitespace); comments do not count.
    fn has_text(&self) -> bool;
    /// Whether `:empty` matches: no element child and no text, by default
    /// those `first_child` and `has_text` see.
    fn empty(&self) -> bool {
        self.first_child().is_none() && !self.has_text()
    }
    /// Host-language link semantics, independent of browsing history.
    fn is_link(&self) -> bool;
    /// Stable for one operation; the caller owns host-language state semantics.
    fn state(&self, _state: State) -> bool {
        false
    }
    /// Whether the host language lays this element as an inline-block
    /// where its display computes to `inline` (HTML's `button`, HTML
    /// §15.5.3); its other displays stand. None by default.
    fn inline_as_block(&self) -> bool {
        false
    }
}

/// The pseudo-elements a selector may end in (Selectors 4 §3.6, CSS 2.2
/// §12.1): `::before` and `::after`, or their legacy one-colon forms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PseudoElement {
    Before,
    After,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Specificity {
    pub ids: u32,
    pub classes: u32,
    pub types: u32,
}

impl Specificity {
    fn add(self, other: Self) -> Self {
        Self {
            ids: self.ids.saturating_add(other.ids),
            classes: self.classes.saturating_add(other.classes),
            types: self.types.saturating_add(other.types),
        }
    }
}

#[derive(Debug)]
pub struct SelectorList {
    selectors: BudgetVec<Complex>,
    maximum: Specificity,
    states: u32,
    depth: usize,
    nested: bool,
    has_relative: bool,
}

#[derive(Debug)]
struct Complex {
    parts: BudgetVec<Part>,
    specificity: Specificity,
    /// The pseudo-element it selects, of the element its parts match.
    pseudo: Option<PseudoElement>,
}

#[derive(Debug)]
struct Part {
    simples: BudgetVec<Simple>,
    relation: Option<Combinator>,
}

#[derive(Clone, Copy, Debug)]
enum Combinator {
    Descendant,
    Child,
    Adjacent,
    Subsequent,
}

#[derive(Debug)]
enum Simple {
    Universal,
    Parent(Parent),
    Type(Text),
    Id(Text),
    Class(Text),
    Attribute(Attribute),
    Root,
    Scope,
    Empty,
    Link,
    Visited,
    Disabled(bool),
    Required,
    State(State),
    Nth {
        a: i64,
        b: i64,
        reverse: bool,
        of_type: bool,
    },
    Only {
        of_type: bool,
    },
    Logical {
        kind: Logical,
        list: SelectorList,
    },
}

#[derive(Clone, Copy, Debug)]
enum Logical {
    Is,
    Where,
    Not,
    Has,
}

#[derive(Debug)]
struct Attribute {
    /// As written: `Element::attribute` folds it for an HTML element.
    name: Text,
    operator: Operator,
    value: Text,
    insensitive: bool,
    prefix: Option<BudgetVec<u16>>,
}

#[derive(Clone, Copy, Debug)]
enum Operator {
    Present,
    Equal,
    Word,
    Dash,
    Prefix,
    Suffix,
    Substring,
}

impl Simple {
    fn specificity(&self) -> Specificity {
        match self {
            Self::Parent(parent) => parent.specificity,
            Self::Universal => Specificity::default(),
            Self::Type(_) => Specificity {
                types: 1,
                ..Specificity::default()
            },
            Self::Id(_) => Specificity {
                ids: 1,
                ..Specificity::default()
            },
            Self::Logical {
                kind: Logical::Where,
                ..
            } => Specificity::default(),
            Self::Logical { list, .. } => list.specificities().max().unwrap_or_default(),
            _ => Specificity {
                classes: 1,
                ..Specificity::default()
            },
        }
    }
}

// Never format an ancestor once per '&' in its descendants.
struct Parent {
    list: BudgetShared<SelectorList>,
    specificity: Specificity,
}

impl core::fmt::Debug for Parent {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("&")
    }
}

impl Parent {
    fn reference(&self) -> Result<Simple, Error> {
        Ok(Simple::Parent(Self {
            list: self.list.try_clone()?,
            specificity: self.specificity,
        }))
    }
}

struct CompileBudget {
    parent: Option<Parent>,
    relative_depth: Option<usize>,
    support_query: bool,
    memory: Budget,
    members: usize,
    parts: usize,
}

impl CompileBudget {
    fn new(memory: &Budget, parent: Option<Parent>, support_query: bool) -> Result<Self, Error> {
        Ok(Self {
            parent,
            relative_depth: None,
            support_query,
            members: 0,
            parts: 0,
            memory: memory.try_clone()?,
        })
    }

    fn member(&mut self) -> Result<(), Error> {
        if self.members == MAX_SELECTORS {
            return Err(Error::Limit("MAX_SELECTORS"));
        }
        self.members += 1;
        Ok(())
    }

    fn part(&mut self) -> Result<(), Error> {
        if self.parts == MAX_SELECTOR_PARTS {
            return Err(Error::Limit("MAX_SELECTOR_PARTS"));
        }
        self.parts += 1;
        Ok(())
    }
}

/// Attribute-name comparisons one match step pays for.
pub(crate) const ATTRIBUTES_PER_STEP: usize = 4;
/// Case-insensitive substring search bytes one match step pays for, beside
/// the byte charge every inspected string takes.
pub(crate) const FOLDED_SEARCH_BYTES_PER_STEP: usize = 4;

const CLASS_BUCKETS: usize = 16;
type ClassFilters = [[Option<(usize, u64)>; 4]; CLASS_BUCKETS];

/// One element's match limit.
pub struct MatchBudget {
    remaining: usize,
    bytes: usize,
    classes: Option<ClassFilters>,
}

impl Default for MatchBudget {
    fn default() -> Self {
        Self::new()
    }
}

impl MatchBudget {
    pub(crate) fn new() -> Self {
        Self {
            remaining: MAX_MATCH_STEPS,
            bytes: 0,
            classes: None,
        }
    }

    // Only a single cascade is guaranteed to stay within one tree.
    pub(crate) fn for_cascade() -> Self {
        Self {
            classes: Some([[None; 4]; CLASS_BUCKETS]),
            ..Self::new()
        }
    }

    fn step(&mut self) -> Result<(), Error> {
        self.charge(1)
    }

    pub(crate) fn charge(&mut self, amount: usize) -> Result<(), Error> {
        self.remaining = self
            .remaining
            .checked_sub(amount)
            .ok_or(Error::Limit("MAX_MATCH_STEPS"))?;
        Ok(())
    }

    /// Inspected string bytes, charged as steps and counted apart.
    fn charge_bytes(&mut self, amount: usize) -> Result<(), Error> {
        self.charge(amount)?;
        self.bytes += amount;
        Ok(())
    }

    pub fn used(&self) -> usize {
        MAX_MATCH_STEPS - self.remaining
    }

    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum IndexKey<'a> {
    Id(&'a Text),
    Class(&'a Text),
    Tag(&'a Text),
    Universal,
}
fn compound_keys<'a>(part: &'a Part, keys: &mut BudgetVec<IndexKey<'a>>) -> Result<bool, Error> {
    for kind in 0..3 {
        for simple in &part.simples {
            let key = match (kind, simple) {
                (0, Simple::Id(s)) => IndexKey::Id(s),
                (1, Simple::Class(s)) => IndexKey::Class(s),
                (2, Simple::Type(s)) => IndexKey::Tag(s),
                _ => continue,
            };
            keys.try_push(key)?;
            return Ok(false);
        }
    }
    for simple in &part.simples {
        if let Simple::Logical {
            kind: Logical::Is | Logical::Where,
            list,
        } = simple
        {
            return list.append_index_keys(keys);
        }
    }
    Ok(true)
}
impl SelectorList {
    fn compiled(selectors: BudgetVec<Complex>) -> Result<Self, Error> {
        let mut states = 0;
        let mut depth = 0;
        let mut nested = false;
        let mut has_relative = false;
        for simple in selectors
            .iter()
            .flat_map(|s| &s.parts)
            .flat_map(|p| &p.simples)
        {
            let inner = match simple {
                Simple::State(value) => {
                    states |= 1 << (*value as u8);
                    continue;
                }
                Simple::Logical { list, kind } => {
                    has_relative |= matches!(kind, Logical::Has);
                    nested |= list.nested;
                    list
                }
                Simple::Parent(parent) => {
                    nested = true;
                    &*parent.list
                }
                _ => continue,
            };
            states |= inner.states;
            has_relative |= inner.has_relative;
            depth = depth.max(inner.depth + 1);
        }
        if depth > MAX_SELECTOR_DEPTH {
            return Err(Error::Limit("MAX_SELECTOR_DEPTH"));
        }
        Ok(Self {
            maximum: selectors
                .iter()
                .map(|s| s.specificity)
                .max()
                .unwrap_or_default(),
            selectors,
            states,
            depth,
            nested,
            has_relative,
        })
    }

    pub(crate) fn uses_state(&self, state: State) -> bool {
        self.states & (1 << (state as u8)) != 0
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.selectors.is_empty()
    }

    fn append_index_keys<'a>(&'a self, keys: &mut BudgetVec<IndexKey<'a>>) -> Result<bool, Error> {
        for selector in &self.selectors {
            if let Some(part) = selector.parts.last() {
                if compound_keys(part, keys)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
    /// The keys of the members selecting `target`, an element itself or
    /// one of its pseudo-elements; none when no member selects it.
    pub(crate) fn index_keys(
        &self,
        target: Option<PseudoElement>,
    ) -> Result<BudgetVec<IndexKey<'_>>, Error> {
        let mut keys = BudgetVec::new(self.selectors.budget())?;
        for selector in self.selectors.iter().filter(|s| s.pseudo == target) {
            if let Some(part) = selector.parts.last() {
                if compound_keys(part, &mut keys)? {
                    keys.clear();
                    keys.try_push(IndexKey::Universal)?;
                    return Ok(keys);
                }
            }
        }
        keys.sort_unstable();
        keys.dedup();
        Ok(keys)
    }
    pub fn parse(input: &str) -> Result<Self, Error> {
        Self::parse_with_budget(input, &crate::memory()?)
    }
    pub fn parse_with_budget(input: &str, memory: &Budget) -> Result<Self, Error> {
        let components = syntax::parse_components_with_budget(input, memory)?;
        Self::from_components(components.value(), memory)
    }
    pub(crate) fn from_components(values: &[Component], memory: &Budget) -> Result<Self, Error> {
        Self::for_rule(values, None, memory)
    }

    pub(crate) fn for_rule(
        values: &[Component],
        parent: Option<&BudgetShared<Self>>,
        memory: &Budget,
    ) -> Result<Self, Error> {
        let parent = match parent {
            Some(list) => Some(Parent {
                list: list.try_clone()?,
                specificity: list.maximum,
            }),
            None => None,
        };
        parse_list(
            values,
            false,
            0,
            &mut CompileBudget::new(memory, parent, false)?,
        )
    }

    /// Conditional Rules 4 §2.1 requires every argument, even in :is().
    pub(crate) fn supports(values: &[Component], memory: &Budget) -> Result<bool, Error> {
        let mut budget = CompileBudget::new(memory, None, true)?;
        budget.member()?;
        match parse_complex(syntax::trim(values), 0, &mut budget) {
            Ok(Some(_)) => Ok(true),
            Ok(None) | Err(Error::InvalidSelector) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn specificities(&self) -> impl Iterator<Item = Specificity> + '_ {
        self.selectors.iter().map(|s| s.specificity)
    }

    fn test_relative<E: Element>(
        &self,
        anchor: &E,
        budget: &mut MatchBudget,
    ) -> Result<bool, Error> {
        // Count path expansion once per :has() call. Attribute bytes
        // and all other work spend the ordinary element budget.
        let mut candidates = MAX_HAS_CANDIDATES;
        for selector in &self.selectors {
            if matches_relative(&selector.parts, anchor, budget, &mut candidates)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Test an element in a query. Stop after the first matching member.
    pub fn test<E: Element>(&self, element: &E, budget: &mut MatchBudget) -> Result<bool, Error> {
        for selector in &self.selectors {
            if selector.pseudo.is_some() {
                budget.step()?;
            } else if matches_complex(&selector.parts, element, budget)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The greatest specificity of the members matching `element` itself;
    /// a member ending in a pseudo-element selects no element.
    pub fn matching_specificity<E: Element>(
        &self,
        element: &E,
    ) -> Result<Option<Specificity>, Error> {
        self.matches_with(element, None, &mut MatchBudget::new())
    }

    /// The greatest specificity of the members selecting `element`'s
    /// `pseudo`-element.
    pub fn matching_pseudo_specificity<E: Element>(
        &self,
        element: &E,
        pseudo: PseudoElement,
    ) -> Result<Option<Specificity>, Error> {
        self.matches_with(element, Some(pseudo), &mut MatchBudget::new())
    }

    /// Members selecting another target are passed over untested.
    pub(crate) fn matches_with<E: Element>(
        &self,
        element: &E,
        target: Option<PseudoElement>,
        budget: &mut MatchBudget,
    ) -> Result<Option<Specificity>, Error> {
        let mut best = None;
        for selector in self.selectors.iter().filter(|s| s.pseudo == target) {
            if matches_complex(&selector.parts, element, budget)? {
                best = Some(best.map_or(selector.specificity, |old: Specificity| {
                    old.max(selector.specificity)
                }));
            }
        }
        Ok(best)
    }
}

fn parse_list(
    values: &[Component],
    forgiving: bool,
    depth: usize,
    budget: &mut CompileBudget,
) -> Result<SelectorList, Error> {
    if forgiving && !any_value(values) {
        return Err(Error::InvalidSelector);
    }
    // Most lists hold one member of one compound with one simple.
    let mut selectors = td_alloc::BudgetVec::with_capacity(&budget.memory, 1)?;
    for member in values.split(|v| v.delim(',')) {
        budget.member()?;
        match parse_complex(syntax::trim(member), depth, budget) {
            Ok(Some(selector)) => selectors.try_push(selector)?,
            Ok(None) => {}
            Err(Error::InvalidSelector) if forgiving && !budget.support_query => {}
            Err(error) => return Err(error),
        }
    }
    SelectorList::compiled(selectors)
}

fn any_value(values: &[Component]) -> bool {
    values.iter().all(|value| match value {
        Component::Token(Token::BadString | Token::BadUrl | Token::Close(_)) => false,
        Component::Block { values, .. } | Component::Function { values, .. } => any_value(values),
        _ => true,
    })
}

struct Cursor<'a> {
    values: &'a [Component],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(values: &'a [Component]) -> Self {
        Self { values, pos: 0 }
    }
    fn peek(&self) -> Option<&'a Component> {
        self.values.get(self.pos)
    }
    fn take(&mut self) -> Option<&'a Component> {
        let value = self.peek()?;
        self.pos += 1;
        Some(value)
    }
    fn space(&mut self) -> bool {
        let before = self.pos;
        while self.peek().is_some_and(Component::whitespace) {
            self.pos += 1;
        }
        before != self.pos
    }
    fn combinator(&mut self, descendant: bool) -> Result<Combinator, Error> {
        let relation = match self.peek() {
            Some(value) if value.delim('>') => Combinator::Child,
            Some(value) if value.delim('+') => Combinator::Adjacent,
            Some(value) if value.delim('~') => Combinator::Subsequent,
            _ if descendant => return Ok(Combinator::Descendant),
            _ => return Err(Error::InvalidSelector),
        };
        let _ = self.take();
        self.space();
        Ok(relation)
    }
    fn end(&self) -> bool {
        self.peek().is_none()
    }
}

fn parse_complex(
    values: &[Component],
    depth: usize,
    budget: &mut CompileBudget,
) -> Result<Option<Complex>, Error> {
    let mut cursor = Cursor::new(values);
    let mut parts = td_alloc::BudgetVec::with_capacity(&budget.memory, 1)?;
    let mut specificity = Specificity::default();
    let mut relation = if budget.relative_depth == Some(depth) {
        budget.part()?;
        Some(cursor.combinator(true)?)
    } else {
        None
    };
    let mut pseudo = None;
    loop {
        if parts.len() == MAX_COMPOUNDS {
            return Err(Error::Limit("MAX_COMPOUNDS"));
        }
        let mut simples = td_alloc::BudgetVec::with_capacity(&budget.memory, 1)?;
        let leading = depth == 0
            && parts.is_empty()
            && budget.parent.is_some()
            && cursor
                .peek()
                .is_some_and(|c| c.delim('>') || c.delim('+') || c.delim('~'));
        match cursor.peek() {
            _ if leading => {
                budget.part()?;
                simples.try_push(
                    budget
                        .parent
                        .as_ref()
                        .ok_or(Error::InvalidContext)?
                        .reference()?,
                )?;
            }
            Some(Component::Token(Token::Ident(name))) => {
                budget.part()?;
                simples.try_push(Simple::Type(syntax::lower_text(&budget.memory, name)?))?;
                let _ = cursor.take();
            }
            Some(value) if value.delim('*') => {
                budget.part()?;
                simples.try_push(Simple::Universal)?;
                let _ = cursor.take();
            }
            _ => {}
        }
        loop {
            let simple = match cursor.peek() {
                Some(value) if value.delim('&') => {
                    budget.part()?;
                    let _ = cursor.take();
                    let parent = budget.parent.as_ref().ok_or(Error::InvalidSelector)?;
                    if budget.relative_depth.is_some() && parent.list.has_relative {
                        return Err(Error::InvalidSelector);
                    }
                    parent.reference()?
                }
                Some(Component::Token(Token::Hash { value, id: true })) => {
                    budget.part()?;
                    let _ = cursor.take();
                    Simple::Id(value.try_clone()?)
                }
                Some(value) if value.delim('.') => {
                    budget.part()?;
                    let _ = cursor.take();
                    let name = cursor
                        .take()
                        .and_then(Component::ident)
                        .ok_or(Error::InvalidSelector)?;
                    Simple::Class(syntax::text(&budget.memory, name)?)
                }
                Some(Component::Block { kind: '[', values }) => {
                    budget.part()?;
                    let _ = cursor.take();
                    Simple::Attribute(parse_attribute(values, &budget.memory)?)
                }
                Some(value) if value.delim(':') => {
                    budget.part()?;
                    let _ = cursor.take();
                    if let Some(element) = pseudo_element(&mut cursor)? {
                        // Never inside a logical function's list.
                        if depth > 0 {
                            return Err(Error::InvalidSelector);
                        }
                        let ParsedPseudo::Generated(element) = element else {
                            if cursor.end() {
                                return Ok(None);
                            }
                            return Err(Error::InvalidSelector);
                        };
                        pseudo = Some(element);
                        break;
                    }
                    pseudo_class(&mut cursor, depth, budget)?
                }
                _ => break,
            };
            simples.try_push(simple)?;
        }
        if pseudo.is_some() {
            // `::before` alone is `*::before`; it counts as a type.
            if simples.is_empty() {
                simples.try_push(Simple::Universal)?;
            }
            specificity = specificity.add(Specificity {
                types: 1,
                ..Specificity::default()
            });
        }
        if simples.is_empty() {
            return Err(Error::InvalidSelector);
        }
        for simple in &simples {
            specificity = specificity.add(simple.specificity());
        }
        parts.try_push(Part { simples, relation })?;
        let spaced = cursor.space();
        if cursor.end() {
            if depth == 0 && budget.parent.is_some() {
                let explicit = parts
                    .iter()
                    .flat_map(|p| &p.simples)
                    .any(|simple| match simple {
                        Simple::Parent(_) => true,
                        Simple::Logical { list, .. } => list.nested,
                        _ => false,
                    });
                if !explicit {
                    if parts.len() == MAX_COMPOUNDS {
                        return Err(Error::Limit("MAX_COMPOUNDS"));
                    }
                    budget.part()?;
                    budget.part()?;
                    let parent = budget.parent.as_ref().ok_or(Error::InvalidContext)?;
                    specificity = specificity.add(parent.specificity);
                    let mut simples = td_alloc::BudgetVec::with_capacity(&budget.memory, 1)?;
                    simples.try_push(parent.reference()?)?;
                    let first = parts.first_mut().ok_or(Error::InvalidContext)?;
                    first.relation = Some(Combinator::Descendant);
                    parts.try_push(Part {
                        simples,
                        relation: None,
                    })?;
                    parts.rotate_right(1);
                }
            }
            break;
        }
        // A pseudo-element ends its selector: td takes no pseudo-class after
        // one, where Selectors 4 allows user-action ones (`::before:hover`).
        if pseudo.is_some() {
            return Err(Error::InvalidSelector);
        }
        relation = Some(cursor.combinator(spaced)?);
        budget.part()?;
    }
    Ok(Some(Complex {
        parts,
        specificity,
        pseudo,
    }))
}

enum ParsedPseudo {
    Generated(PseudoElement),
    Inert,
}

fn pseudo_element(cursor: &mut Cursor<'_>) -> Result<Option<ParsedPseudo>, Error> {
    let double = cursor.peek().is_some_and(|v| v.delim(':'));
    let at = if double { 1 } else { 0 };
    let name = cursor.values.get(cursor.pos + at).and_then(|v| match v {
        Component::Token(Token::Ident(name)) => Some(name.as_str()),
        _ => None,
    });
    let element = match name.and_then(|n| syntax::keyword(n, &["before", "after"])) {
        Some("before") => PseudoElement::Before,
        Some("after") => PseudoElement::After,
        _ if double
            && name.is_some_and(|n| {
                syntax::keyword(n, &["placeholder", "selection"]).is_some()
                    || n.len() > 8
                        && n.get(..8)
                            .is_some_and(|p| p.eq_ignore_ascii_case("-webkit-"))
            }) =>
        {
            cursor.pos += 2;
            return Ok(Some(ParsedPseudo::Inert));
        }
        _ if double => return Err(Error::InvalidSelector),
        _ => return Ok(None),
    };
    cursor.pos += at + 1;
    Ok(Some(ParsedPseudo::Generated(element)))
}

fn parse_attribute(values: &[Component], memory: &Budget) -> Result<Attribute, Error> {
    let mut cursor = Cursor::new(syntax::trim(values));
    let name = cursor
        .take()
        .and_then(Component::ident)
        .ok_or(Error::InvalidSelector)?;
    let name = syntax::text(memory, name)?;
    cursor.space();
    if cursor.end() {
        return Ok(Attribute {
            name,
            operator: Operator::Present,
            value: syntax::text(memory, "")?,
            insensitive: false,
            prefix: None,
        });
    }
    let operator = match cursor.take() {
        Some(value) if value.delim('=') => Operator::Equal,
        Some(Component::Token(Token::Delim(ch))) => {
            let operator = match ch {
                '~' => Operator::Word,
                '|' => Operator::Dash,
                '^' => Operator::Prefix,
                '$' => Operator::Suffix,
                '*' => Operator::Substring,
                _ => return Err(Error::InvalidSelector),
            };
            if !cursor.take().is_some_and(|v| v.delim('=')) {
                return Err(Error::InvalidSelector);
            }
            operator
        }
        _ => return Err(Error::InvalidSelector),
    };
    cursor.space();
    let value = match cursor.take() {
        Some(Component::Token(Token::Ident(value) | Token::String(value))) => value.try_clone()?,
        _ => return Err(Error::InvalidSelector),
    };
    cursor.space();
    let insensitive = match cursor.take() {
        None => false,
        Some(item) if item.ident().is_some_and(|n| n.eq_ignore_ascii_case("i")) => true,
        Some(item) if item.ident().is_some_and(|n| n.eq_ignore_ascii_case("s")) => false,
        _ => return Err(Error::InvalidSelector),
    };
    cursor.space();
    if !cursor.end() {
        return Err(Error::InvalidSelector);
    }
    let prefix = if insensitive && matches!(operator, Operator::Substring) && !value.is_empty() {
        Some(substring_prefix(value.as_bytes(), memory)?)
    } else {
        None
    };
    Ok(Attribute {
        name,
        operator,
        value,
        insensitive,
        prefix,
    })
}

fn pseudo_class(
    cursor: &mut Cursor<'_>,
    depth: usize,
    budget: &mut CompileBudget,
) -> Result<Simple, Error> {
    match cursor.take() {
        Some(Component::Token(Token::Ident(name))) => {
            let name = syntax::keyword(
                name,
                &[
                    "root",
                    "scope",
                    "empty",
                    "link",
                    "visited",
                    "hover",
                    "active",
                    "focus-within",
                    "placeholder-shown",
                    "disabled",
                    "enabled",
                    "required",
                    "focus",
                    "focus-visible",
                    "target",
                    "checked",
                    "popover-open",
                    "first-child",
                    "last-child",
                    "first-of-type",
                    "last-of-type",
                    "only-child",
                    "only-of-type",
                ],
            )
            .ok_or(Error::InvalidSelector)?;
            Ok(match name {
                "root" => Simple::Root,
                "scope" => Simple::Scope,
                "empty" => Simple::Empty,
                "link" => Simple::Link,
                "visited" => Simple::Visited,
                "hover" => Simple::State(State::Hover),
                "active" => Simple::State(State::Active),
                "focus-within" => Simple::State(State::FocusWithin),
                "placeholder-shown" => Simple::State(State::PlaceholderShown),
                "disabled" => Simple::Disabled(true),
                "enabled" => Simple::Disabled(false),
                "required" => Simple::Required,
                "focus" => Simple::State(State::Focus),
                "focus-visible" => Simple::State(State::FocusVisible),
                "target" => Simple::State(State::Target),
                "checked" => Simple::State(State::Checked),
                "popover-open" => Simple::State(State::PopoverOpen),
                "first-child" | "last-child" | "first-of-type" | "last-of-type" => Simple::Nth {
                    a: 0,
                    b: 1,
                    reverse: name.starts_with("last"),
                    of_type: name.ends_with("of-type"),
                },
                "only-child" | "only-of-type" => Simple::Only {
                    of_type: name.ends_with("of-type"),
                },
                _ => return Err(Error::InvalidSelector),
            })
        }
        Some(Component::Function { name, values }) => {
            let name = syntax::keyword(
                name,
                &[
                    "is",
                    "where",
                    "not",
                    "has",
                    "nth-child",
                    "nth-last-child",
                    "nth-of-type",
                    "nth-last-of-type",
                ],
            )
            .ok_or(Error::InvalidSelector)?;
            match name {
                "is" | "where" | "not" | "has" => {
                    if depth == MAX_SELECTOR_DEPTH {
                        return Err(Error::Limit("MAX_SELECTOR_DEPTH"));
                    }
                    let kind = match name {
                        "is" => Logical::Is,
                        "where" => Logical::Where,
                        "has" if budget.relative_depth.is_none() => Logical::Has,
                        "has" => return Err(Error::InvalidSelector),
                        _ => Logical::Not,
                    };
                    let list = if matches!(kind, Logical::Has) {
                        budget.relative_depth = Some(depth + 1);
                        let parsed = parse_list(values, false, depth + 1, budget);
                        budget.relative_depth = None;
                        parsed?
                    } else {
                        parse_list(values, !matches!(kind, Logical::Not), depth + 1, budget)?
                    };
                    Ok(Simple::Logical { kind, list })
                }
                "nth-child" | "nth-last-child" | "nth-of-type" | "nth-last-of-type" => {
                    let (a, b) = nth(values)?;
                    Ok(Simple::Nth {
                        a,
                        b,
                        reverse: name.contains("last"),
                        of_type: name.ends_with("of-type"),
                    })
                }
                _ => Err(Error::InvalidSelector),
            }
        }
        _ => Err(Error::InvalidSelector),
    }
}

fn coefficient(text: &str) -> Result<i64, Error> {
    let value = text
        .parse::<i64>()
        .map_err(|_| Error::Limit("MAX_NTH_COEFFICIENT"))?;
    if !(-MAX_NTH_COEFFICIENT..=MAX_NTH_COEFFICIENT).contains(&value) {
        return Err(Error::Limit("MAX_NTH_COEFFICIENT"));
    }
    Ok(value)
}

fn integer(value: &Component, signless: bool) -> Result<i64, Error> {
    match value {
        Component::Token(Token::Number(Number {
            representation,
            integer: true,
        })) if !signless || representation.starts_with(|c: char| c.is_ascii_digit()) => {
            coefficient(representation)
        }
        _ => Err(Error::InvalidSelector),
    }
}

// Syntax §6.2, expressed in tokens so whitespace cannot glue "2 n" into 2n.
fn nth(values: &[Component]) -> Result<(i64, i64), Error> {
    let mut cursor = Cursor::new(syntax::trim(values));
    let plus = cursor.peek().is_some_and(|v| v.delim('+'));
    if plus {
        let _ = cursor.take();
    }
    let first = cursor.take().ok_or(Error::InvalidSelector)?;
    let (a, unit) = match first {
        Component::Token(Token::Ident(name)) => {
            let name = name.as_str();
            if !plus && (name.eq_ignore_ascii_case("odd") || name.eq_ignore_ascii_case("even")) {
                if !cursor.end() {
                    return Err(Error::InvalidSelector);
                }
                return Ok((2, i64::from(name.eq_ignore_ascii_case("odd"))));
            }
            if let Some(unit) = name
                .get(..2)
                .filter(|s| !plus && s.eq_ignore_ascii_case("-n"))
                .and_then(|_| name.get(2..))
            {
                (-1, unit)
            } else if let Some(unit) = name
                .get(..1)
                .filter(|s| s.eq_ignore_ascii_case("n"))
                .and_then(|_| name.get(1..))
            {
                (1, unit)
            } else {
                return Err(Error::InvalidSelector);
            }
        }
        Component::Token(Token::Dimension(number, name)) if !plus && number.integer => {
            let name = name.as_str();
            let unit = name
                .get(..1)
                .filter(|s| s.eq_ignore_ascii_case("n"))
                .and_then(|_| name.get(1..))
                .ok_or(Error::InvalidSelector)?;
            (coefficient(&number.representation)?, unit)
        }
        _ if !plus && cursor.end() => return Ok((0, integer(first, false)?)),
        _ => return Err(Error::InvalidSelector),
    };
    cursor.space();
    if let Some(digits) = unit.strip_prefix('-').filter(|s| !s.is_empty()) {
        if !digits.bytes().all(|c| c.is_ascii_digit()) || !cursor.end() {
            return Err(Error::InvalidSelector);
        }
        return Ok((a, -coefficient(digits)?));
    }
    let b = if unit == "-" {
        integer(cursor.take().ok_or(Error::InvalidSelector)?, true)?
            .checked_neg()
            .ok_or(Error::InvalidSelector)?
    } else if unit.is_empty() {
        match cursor.take() {
            None => 0,
            Some(Component::Token(Token::Delim(sign @ ('+' | '-')))) => {
                cursor.space();
                let value = integer(cursor.take().ok_or(Error::InvalidSelector)?, true)?;
                if *sign == '-' {
                    -value
                } else {
                    value
                }
            }
            Some(value @ Component::Token(Token::Number(number)))
                if number.representation.starts_with(['+', '-']) =>
            {
                integer(value, false)?
            }
            _ => return Err(Error::InvalidSelector),
        }
    } else {
        return Err(Error::InvalidSelector);
    };
    cursor.space();
    if !cursor.end() {
        return Err(Error::InvalidSelector);
    }
    Ok((a, b))
}

pub(crate) fn checked<'a>(text: &'a str, budget: &mut MatchBudget) -> Result<&'a str, Error> {
    if text.len() > MAX_ELEMENT_BYTES {
        return Err(Error::Limit("MAX_ELEMENT_BYTES"));
    }
    budget.charge_bytes(text.len())?;
    Ok(text)
}

pub(crate) fn attribute<'a, E: Element>(
    element: &'a E,
    name: &str,
    budget: &mut MatchBudget,
) -> Result<Option<&'a str>, Error> {
    budget.charge(element.attribute_count() / ATTRIBUTES_PER_STEP)?;
    element
        .attribute(name)
        .map(|s| checked(s, budget))
        .transpose()
}

// A constant-time negative test. A set bit still needs the exact test.
fn class_bit(name: &str) -> u64 {
    let bytes = name.as_bytes();
    let first = usize::from(bytes.first().copied().unwrap_or_default());
    let last = usize::from(bytes.last().copied().unwrap_or_default());
    1 << ((name.len() ^ (first * 7) ^ last) & 63)
}

fn matches_class<E: Element>(
    element: &E,
    name: &str,
    budget: &mut MatchBudget,
) -> Result<bool, Error> {
    let key = budget.classes.as_ref().and_then(|_| element.class_key());
    if let Some(key) = key {
        let slot = key % CLASS_BUCKETS;
        let saved = budget
            .classes
            .as_ref()
            .and_then(|filters| filters.get(slot))
            .and_then(|bucket| bucket.iter().flatten().find(|(old, _)| *old == key));
        if let Some((_, mask)) = saved {
            if mask & class_bit(name) == 0 {
                return Ok(false);
            }
        } else {
            let mut found = false;
            let mut mask = 0;
            if let Some(classes) = attribute(element, "class", budget)? {
                for word in classes.split(html_space).filter(|word| !word.is_empty()) {
                    mask |= class_bit(word);
                    found |= word == name;
                }
            }
            if let Some(bucket) = budget
                .classes
                .as_mut()
                .and_then(|filters| filters.get_mut(slot))
            {
                bucket.rotate_right(1);
                if let Some(entry) = bucket.first_mut() {
                    *entry = Some((key, mask));
                }
            }
            return Ok(found);
        }
    }
    Ok(
        attribute(element, "class", budget)?
            .is_some_and(|s| s.split(html_space).any(|c| c == name)),
    )
}

pub(crate) fn html_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c')
}

// Compile a linear-time ASCII-insensitive substring search once per selector.
fn substring_prefix(value: &[u8], memory: &Budget) -> Result<BudgetVec<u16>, Error> {
    let mut prefix = BudgetVec::filled(memory, value.len(), 0u16)?;
    let mut matched = 0usize;
    for (index, byte) in value.iter().enumerate().skip(1) {
        while matched > 0
            && !value
                .get(matched)
                .is_some_and(|old| old.eq_ignore_ascii_case(byte))
        {
            matched = usize::from(*prefix.get(matched - 1).ok_or(Error::InvalidSelector)?);
        }
        if value
            .get(matched)
            .is_some_and(|old| old.eq_ignore_ascii_case(byte))
        {
            matched += 1;
        }
        *prefix.get_mut(index).ok_or(Error::InvalidSelector)? =
            u16::try_from(matched).map_err(|_| Error::InvalidSelector)?;
    }
    Ok(prefix)
}
fn insensitive_contains(actual: &[u8], value: &[u8], prefix: &[u16]) -> bool {
    if value.is_empty() {
        return true;
    }
    let mut matched = 0usize;
    for byte in actual {
        while matched > 0
            && !value
                .get(matched)
                .is_some_and(|old| old.eq_ignore_ascii_case(byte))
        {
            matched = prefix.get(matched - 1).map_or(0, |n| usize::from(*n));
        }
        if value
            .get(matched)
            .is_some_and(|old| old.eq_ignore_ascii_case(byte))
        {
            matched += 1;
        }
        if matched == value.len() {
            return true;
        }
    }
    false
}

impl Attribute {
    fn matches(&self, actual: &str) -> bool {
        let equals = |a: &str, b: &str| {
            if self.insensitive {
                a.eq_ignore_ascii_case(b)
            } else {
                a == b
            }
        };
        let value = self.value.as_str();
        match self.operator {
            Operator::Present => true,
            Operator::Equal => equals(actual, value),
            Operator::Word => {
                !value.is_empty() && actual.split(html_space).any(|word| equals(word, value))
            }
            Operator::Dash => {
                equals(actual, value)
                    || (actual.get(..value.len()).is_some_and(|s| equals(s, value))
                        && actual.as_bytes().get(value.len()) == Some(&b'-'))
            }
            Operator::Prefix => {
                !value.is_empty() && actual.get(..value.len()).is_some_and(|s| equals(s, value))
            }
            Operator::Suffix => {
                !value.is_empty()
                    && actual
                        .len()
                        .checked_sub(value.len())
                        .and_then(|n| actual.get(n..))
                        .is_some_and(|s| equals(s, value))
            }
            Operator::Substring => {
                !value.is_empty()
                    && if self.insensitive {
                        self.prefix.as_ref().is_some_and(|prefix| {
                            insensitive_contains(actual.as_bytes(), value.as_bytes(), prefix)
                        })
                    } else {
                        actual.contains(value)
                    }
            }
        }
    }
}

/// A relative selector advances from the anchor. Recurse only along
/// the bounded selector, never along the document's descendant chain.
fn matches_relative<E: Element>(
    parts: &[Part],
    anchor: &E,
    budget: &mut MatchBudget,
    candidates: &mut usize,
) -> Result<bool, Error> {
    let (part, rest) = parts.split_first().ok_or(Error::InvalidContext)?;
    let relation = part.relation.ok_or(Error::InvalidContext)?;
    budget.step()?;
    let mut next = match relation {
        Combinator::Descendant | Combinator::Child => anchor.first_child(),
        Combinator::Adjacent | Combinator::Subsequent => anchor.next_sibling(),
    };
    let mut depth = 1;
    while let Some(mut current) = next {
        *candidates = candidates
            .checked_sub(1)
            .ok_or(Error::Limit("MAX_HAS_CANDIDATES"))?;
        if matches_compound(part, &current, budget)?
            && (rest.is_empty() || matches_relative(rest, &current, budget, candidates)?)
        {
            return Ok(true);
        }
        if matches!(relation, Combinator::Adjacent) {
            return Ok(false);
        }
        if matches!(relation, Combinator::Descendant) {
            budget.step()?;
            next = current.first_child();
            if next.is_some() {
                depth += 1;
                continue;
            }
        }
        loop {
            budget.step()?;
            next = current.next_sibling();
            if next.is_some() || depth == 1 {
                break;
            }
            budget.step()?;
            let Some(parent) = current.parent() else {
                return Ok(false);
            };
            current = parent;
            depth -= 1;
        }
    }
    Ok(false)
}

fn matches_compound<E: Element>(
    part: &Part,
    element: &E,
    budget: &mut MatchBudget,
) -> Result<bool, Error> {
    for simple in &part.simples {
        if !matches_simple(simple, element, budget)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn matches_complex<E: Element>(
    parts: &[Part],
    element: &E,
    budget: &mut MatchBudget,
) -> Result<bool, Error> {
    budget.step()?;
    let Some((part, previous)) = parts.split_last() else {
        return Ok(false);
    };
    let Some(relation) = part.relation else {
        return matches_compound(part, element, budget);
    };
    // For a selector like .panel :has(.active), check the simple
    // ancestor before searching a possibly large subtree.
    if let (
        [Simple::Logical {
            kind: Logical::Has, ..
        }],
        [ancestor],
        Combinator::Descendant | Combinator::Child,
    ) = (part.simples.as_slice(), previous, relation)
    {
        if matches!(
            ancestor.simples.as_slice(),
            [Simple::Class(_) | Simple::Id(_) | Simple::Type(_)]
        ) {
            return Ok(matches_previous(previous, relation, element, budget)?
                && matches_compound(part, element, budget)?);
        }
    }
    Ok(matches_compound(part, element, budget)?
        && matches_previous(previous, relation, element, budget)?)
}

fn matches_previous<E: Element>(
    previous: &[Part],
    relation: Combinator,
    element: &E,
    budget: &mut MatchBudget,
) -> Result<bool, Error> {
    let mut current = *element;
    loop {
        budget.step()?;
        let next = match relation {
            Combinator::Descendant | Combinator::Child => current.parent(),
            Combinator::Adjacent | Combinator::Subsequent => current.previous_sibling(),
        };
        let Some(next) = next else {
            return Ok(false);
        };
        if matches_complex(previous, &next, budget)? {
            return Ok(true);
        }
        if matches!(relation, Combinator::Child | Combinator::Adjacent) {
            return Ok(false);
        }
        current = next;
    }
}

/// `Element::place`, walked where the caller's tree does not know it. A
/// walk stops once past `most`, whose places the test cannot tell apart:
/// at once where that is no place.
fn position<E: Element>(
    element: &E,
    reverse: bool,
    of_type: bool,
    most: i64,
    budget: &mut MatchBudget,
) -> Result<i64, Error> {
    if let Some(place) = element.place(reverse, of_type) {
        budget.step()?;
        return Ok(i64::from(place));
    }
    let tag = if of_type {
        Some(checked(element.tag_name(), budget)?)
    } else {
        None
    };
    let mut current = *element;
    let mut count = 1i64;
    while count <= most {
        budget.step()?;
        let next = if reverse {
            current.next_sibling()
        } else {
            current.previous_sibling()
        };
        let Some(next) = next else {
            return Ok(count);
        };
        if match tag {
            Some(tag) => checked(next.tag_name(), budget)?.eq_ignore_ascii_case(tag),
            None => true,
        } {
            count += 1;
        }
        current = next;
    }
    Ok(count)
}
// HTML's enabled elements. Charge every link, including the search for
// an earlier legend, against the same candidate as the selector.
fn disabled<E: Element>(element: &E, budget: &mut MatchBudget) -> Result<Option<bool>, Error> {
    let Some(kind) = syntax::keyword(
        checked(element.tag_name(), budget)?,
        &[
            "button", "input", "select", "textarea", "fieldset", "option", "optgroup",
        ],
    ) else {
        return Ok(None);
    };
    if attribute(element, "disabled", budget)?.is_some() {
        return Ok(Some(true));
    }
    if matches!(kind, "option" | "optgroup") {
        if kind == "option" {
            budget.step()?;
            if let Some(parent) = element.parent() {
                if checked(parent.tag_name(), budget)?.eq_ignore_ascii_case("optgroup") {
                    return Ok(Some(attribute(&parent, "disabled", budget)?.is_some()));
                }
            }
        }
        return Ok(Some(false));
    }
    let mut child = *element;
    loop {
        budget.step()?;
        let Some(parent) = child.parent() else {
            return Ok(Some(false));
        };
        if checked(parent.tag_name(), budget)?.eq_ignore_ascii_case("fieldset")
            && attribute(&parent, "disabled", budget)?.is_some()
        {
            if !checked(child.tag_name(), budget)?.eq_ignore_ascii_case("legend") {
                return Ok(Some(true));
            }
            let mut at = child;
            loop {
                budget.step()?;
                let Some(prev) = at.previous_sibling() else {
                    break;
                };
                if checked(prev.tag_name(), budget)?.eq_ignore_ascii_case("legend") {
                    return Ok(Some(true));
                }
                at = prev;
            }
        }
        child = parent;
    }
}

fn required<E: Element>(element: &E, budget: &mut MatchBudget) -> Result<bool, Error> {
    let tag = checked(element.tag_name(), budget)?;
    if syntax::keyword(tag, &["select", "textarea", "input"]).is_none()
        || attribute(element, "required", budget)?.is_none()
    {
        return Ok(false);
    }
    Ok(!tag.eq_ignore_ascii_case("input")
        || attribute(element, "type", budget)?.is_none_or(|kind| {
            syntax::keyword(
                kind,
                &[
                    "hidden", "range", "color", "submit", "image", "reset", "button",
                ],
            )
            .is_none()
        }))
}

fn public_input<E: Element>(
    element: &E,
    budget: &mut MatchBudget,
    allow_checkbox: bool,
) -> Result<bool, Error> {
    Ok(attribute(element, "type", budget)?.is_none_or(|kind| {
        syntax::keyword(kind, &["text", "search"]).is_some()
            || (allow_checkbox && kind.eq_ignore_ascii_case("checkbox"))
    }) && attribute(element, "autocomplete", budget)?
        .is_none_or(|a| syntax::keyword(a, &["on", "off"]).is_some()))
}

fn matches_simple<E: Element>(
    simple: &Simple,
    element: &E,
    budget: &mut MatchBudget,
) -> Result<bool, Error> {
    budget.step()?;
    Ok(match simple {
        Simple::Universal => true,
        Simple::Parent(parent) => parent.list.test(element, budget)?,
        Simple::Type(name) => checked(element.tag_name(), budget)?.eq_ignore_ascii_case(name),
        Simple::Id(name) => attribute(element, "id", budget)? == Some(name.as_str()),
        Simple::Class(name) => matches_class(element, name, budget)?,
        Simple::Attribute(test) => {
            // Filter before lookup. Even a length charge can reveal a private default.
            if test.name.eq_ignore_ascii_case("value")
                && checked(element.tag_name(), budget)?.eq_ignore_ascii_case("input")
                && !public_input(element, budget, true)?
            {
                return Ok(false);
            }
            budget.charge_bytes(test.value.len())?;
            match attribute(element, &test.name, budget)? {
                Some(value) => {
                    if test.prefix.is_some() {
                        budget.charge(value.len() / FOLDED_SEARCH_BYTES_PER_STEP)?;
                    }
                    test.matches(value)
                }
                None => false,
            }
        }
        Simple::Root => {
            budget.step()?;
            element.is_root()
        }
        Simple::Scope => {
            budget.step()?;
            element.is_scope()
        }
        Simple::Empty => {
            budget.step()?;
            element.empty()
        }
        Simple::Link => {
            budget.charge(element.link_attribute_count() / ATTRIBUTES_PER_STEP)?;
            element.is_link()
        }
        Simple::Visited => false,
        Simple::Disabled(expected) => disabled(element, budget)? == Some(*expected),
        Simple::Required => required(element, budget)?,
        Simple::State(State::PlaceholderShown) => {
            checked(element.tag_name(), budget)?.eq_ignore_ascii_case("input")
                && public_input(element, budget, false)?
                && attribute(element, "placeholder", budget)?.is_some()
                && element.state(State::PlaceholderShown)
        }
        Simple::State(state) => element.state(*state),
        Simple::Logical {
            kind: Logical::Has,
            list,
        } => list.test_relative(element, budget)?,
        Simple::Logical { kind, list } => {
            let matches = list.matches_with(element, None, budget)?.is_some();
            if matches!(kind, Logical::Not) {
                !matches
            } else {
                matches
            }
        }
        Simple::Nth {
            a,
            b,
            reverse,
            of_type,
        } => {
            // Only a positive step reaches a place past `b`.
            let most = if *a > 0 { i64::MAX } else { *b };
            let index = position(element, *reverse, *of_type, most, budget)?;
            let delta = index - b;
            if *a == 0 {
                delta == 0
            } else {
                delta % a == 0 && delta / a >= 0
            }
        }
        Simple::Only { of_type } => {
            position(element, false, *of_type, 1, budget)? == 1
                && position(element, true, *of_type, 1, budget)? == 1
        }
    })
}

#[cfg(test)]
mod tests;
