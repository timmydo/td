//! Computed custom properties and bounded token substitution.
use crate::syntax::Text;
use crate::syntax::{self, Component, Declaration, Token};
use crate::{Error, MAX_NESTING};
use td_alloc::{BudgetMap, BudgetShared, BudgetVec};

pub const MAX_CUSTOM_PROPERTIES: usize = 8192;
pub const MAX_CUSTOM_BYTES: usize = 1024 * 1024;
pub const MAX_VARIABLE_DEPTH: usize = 64;
pub const MAX_SUBSTITUTION_COMPONENTS: usize = 262_144;
pub const MAX_SUBSTITUTION_BYTES: usize = 4 * 1024 * 1024;

/// Conservative check before parsing an attribute. CSS escapes can
/// spell a function name, including var, without the literal bytes.
pub fn may_reference(text: &str) -> bool {
    text.contains('\\')
        || text
            .as_bytes()
            .windows(4)
            .any(|s| s.eq_ignore_ascii_case(b"var("))
}

pub(crate) type Tokens = BudgetShared<BudgetVec<Component>>;
type CustomValue = Option<Tokens>;
/// One computed custom property. Its stored bytes are kept beside it, so an
/// override need not walk the value it replaces.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct Entry {
    pub(crate) value: CustomValue,
    bytes: usize,
}
impl Entry {
    const INVALID: Self = Self {
        value: None,
        bytes: 0,
    };
    fn new(value: CustomValue) -> Self {
        let bytes = value.as_ref().map_or(0, |tokens| stored_bytes(tokens));
        Self { value, bytes }
    }
    fn try_clone(&self) -> Result<Self, Error> {
        Ok(Self {
            value: copy_value(Some(&self.value))?,
            bytes: self.bytes,
        })
    }
}
#[derive(Debug)]
pub struct CustomProperties {
    pub(crate) entries: BudgetShared<BudgetMap<Text, Entry>>,
    bytes: usize,
    pub(crate) drawing: Option<[u64; 2]>,
}
impl PartialEq for CustomProperties {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes && self.entries == other.entries
    }
}
impl Eq for CustomProperties {}
impl CustomProperties {
    pub(crate) fn new(memory: &td_alloc::Budget) -> Result<Self, Error> {
        Ok(Self {
            entries: BudgetShared::new(memory, BudgetMap::new(memory)?)?,
            drawing: None,
            bytes: 0,
        })
    }
    pub(crate) fn try_clone(&self) -> Result<Self, td_alloc::BudgetError> {
        Ok(Self {
            entries: self.entries.try_clone()?,
            drawing: self.drawing,
            bytes: self.bytes,
        })
    }
    pub(crate) fn get(&self, name: &str) -> Option<&[Component]> {
        self.entries
            .get(name)
            .and_then(|entry| entry.value.as_ref().map(|tokens| &***tokens))
    }
}
#[derive(Debug)]
pub(crate) enum CustomSpecified {
    Inherit,
    Invalid,
    Tokens(Tokens),
}
#[derive(Debug)]
pub(crate) struct CustomDeclaration {
    pub name: Text,
    pub value: CustomSpecified,
    pub important: bool,
}
#[derive(Debug)]
pub(crate) struct Pending {
    pub name: Text,
    pub tokens: Tokens,
    /// The sheet declaring it, as `values::parse_declaration` takes it.
    pub sheet: Option<u16>,
}
/// Result of checking and expanding a parsed value.
pub enum Substitution {
    Unchanged,
    Invalid,
    Tokens(BudgetVec<Component>),
}

/// The custom-property cascade and token substitution for one element.
/// A reader of an embedded document can also bound the work it lends.
pub struct Budget {
    pub(crate) memory: td_alloc::Budget,
    pub(crate) components: usize,
    pub(crate) bytes: usize,
    /// Inherited entries copied into a changed map, outside the charges.
    pub(crate) copies: usize,
    spent: usize,
    limit: usize,
}
impl Budget {
    pub(crate) fn new(memory: &td_alloc::Budget) -> Result<Self, Error> {
        Self::limited(memory, usize::MAX)
    }

    pub fn limited(memory: &td_alloc::Budget, limit: usize) -> Result<Self, Error> {
        Ok(Self {
            memory: memory.try_clone()?,
            components: 0,
            bytes: 0,
            copies: 0,
            spent: 0,
            limit,
        })
    }

    /// The attempted charge, including a step refused past the limit.
    pub fn spent(&self) -> usize {
        self.spent
    }

    fn spend(&mut self, units: usize) -> Result<(), Error> {
        self.spent = self.spent.saturating_add(units);
        if self.spent > self.limit {
            return Err(Error::Limit("MAX_SUBSTITUTION_WORK"));
        }
        Ok(())
    }

    /// Apply custom declarations of equal specificity in source order.
    /// The caller has already charged the sheet and its syntax.
    pub fn overlay(
        &mut self,
        parent: Option<&CustomProperties>,
        declarations: &[Declaration],
    ) -> Result<CustomProperties, Error> {
        let mut parsed = BudgetVec::new(&self.memory)?;
        let steps = (usize::BITS - declarations.len().leading_zeros()) as usize + 1;
        for (i, d) in declarations.iter().enumerate() {
            self.spend(d.name().len().saturating_add(1).saturating_mul(steps))?;
            if !is_name(d.name()) || self.inspect(d.value())?.is_none() {
                continue;
            }
            if let Some(item) = parse_inspected(d, &self.memory)? {
                parsed.try_push((item, i))?;
            }
        }
        let mut candidates = td_alloc::BudgetVec::with_capacity(&self.memory, parsed.len())?;
        for (item, order) in parsed.iter() {
            candidates.try_push((item, (item.important, *order)))?;
        }
        let winners = winners(&mut candidates, &self.memory)?;
        if let Some(parent) = parent.filter(|_| !winners.is_empty()) {
            self.spend(parent.bytes.saturating_add(parent.entries.len()))?;
        }
        compute(winners, parent, self)
    }

    /// Expand an already parsed value using the computed map. An invalid
    /// reference invalidates the whole value, including unused fallbacks.
    /// A missing map supplies no names but still permits fallbacks.
    pub fn resolve(
        &mut self,
        custom: Option<&CustomProperties>,
        values: &[Component],
    ) -> Result<Substitution, Error> {
        match self.inspect(values)? {
            None => Ok(Substitution::Invalid),
            Some(false) => Ok(Substitution::Unchanged),
            Some(true) => Ok(substitute(values, custom, self)?
                .map_or(Substitution::Invalid, Substitution::Tokens)),
        }
    }

    fn inspect(&mut self, values: &[Component]) -> Result<Option<bool>, Error> {
        inspect_inner(values, true, 0, &mut |n| self.spend(n))
    }

    fn charge(&mut self, bytes: usize) -> Result<(), Error> {
        self.spend(bytes.saturating_add(1))?;
        if self.components == MAX_SUBSTITUTION_COMPONENTS {
            return Err(Error::Limit("MAX_SUBSTITUTION_COMPONENTS"));
        }
        self.components += 1;
        let next = self
            .bytes
            .checked_add(bytes)
            .filter(|n| *n <= MAX_SUBSTITUTION_BYTES)
            .ok_or(Error::Limit("MAX_SUBSTITUTION_BYTES"))?;
        self.bytes = next;
        Ok(())
    }
}
pub(crate) fn winners<P: Ord>(
    candidates: &mut [(&CustomDeclaration, P)],
    memory: &td_alloc::Budget,
) -> Result<BudgetMap<Text, CustomSpecified>, Error> {
    candidates.sort_unstable_by(|(a, x), (b, y)| a.name.cmp(&b.name).then(x.cmp(y)));
    // Each name's last candidate has the highest priority and wins.
    let mut local = BudgetMap::new(memory)?;
    let mut ordered = candidates.iter().peekable();
    while let Some((declaration, _)) = ordered.next() {
        if ordered
            .peek()
            .is_some_and(|(next, _)| next.name == declaration.name)
        {
            continue;
        }
        if local.len() == MAX_CUSTOM_PROPERTIES {
            return Err(Error::Limit("MAX_CUSTOM_PROPERTIES"));
        }
        local.try_insert(
            declaration.name.try_clone()?,
            declaration.value.try_clone()?,
        )?;
    }
    Ok(local)
}

pub(crate) fn is_name(name: &str) -> bool {
    name.starts_with("--") && name.len() > 2
}
fn args(values: &[Component]) -> Option<(&str, Option<&[Component]>)> {
    let comma = values.iter().position(|v| v.delim(','));
    let first = syntax::trim(values.get(..comma.unwrap_or(values.len()))?);
    let [name] = first else {
        return None;
    };
    let name = name.ident().filter(|n| is_name(n))?;
    Some((name, comma.and_then(|i| values.get(i + 1..))))
}
/// None means syntactically invalid; Some records whether var occurs.
pub(crate) fn inspect(values: &[Component]) -> Option<bool> {
    inspect_inner(values, true, 0, &mut |_| {
        Ok::<_, core::convert::Infallible>(())
    })
    .ok()
    .flatten()
}
fn inspect_inner<E>(
    values: &[Component],
    top: bool,
    depth: usize,
    charge: &mut impl FnMut(usize) -> Result<(), E>,
) -> Result<Option<bool>, E> {
    if depth > MAX_NESTING {
        return Ok(None);
    }
    charge(values.len())?;
    let mut found = false;
    for c in values {
        let (inner, top) = match c {
            Component::Token(Token::BadString | Token::BadUrl | Token::Close(_)) => {
                return Ok(None)
            }
            Component::Token(Token::Delim('!' | ';')) if top => return Ok(None),
            Component::Function { name, values } if name.eq_ignore_ascii_case("var") => {
                charge(values.len())?;
                let Some((_, fallback)) = args(values) else {
                    return Ok(None);
                };
                found = true;
                let Some(fallback) = fallback else { continue };
                (fallback, true)
            }
            Component::Block { values, .. } | Component::Function { values, .. } => {
                (values.as_slice(), false)
            }
            _ => continue,
        };
        let Some(nested) = inspect_inner(inner, top, depth + 1, charge)? else {
            return Ok(None);
        };
        found |= nested;
    }
    Ok(Some(found))
}
pub(crate) fn parse(
    declaration: &Declaration,
    memory: &td_alloc::Budget,
) -> Result<Option<CustomDeclaration>, Error> {
    if !is_name(declaration.name()) || inspect(declaration.value()).is_none() {
        return Ok(None);
    }
    parse_inspected(declaration, memory)
}
fn parse_inspected(
    declaration: &Declaration,
    memory: &td_alloc::Budget,
) -> Result<Option<CustomDeclaration>, Error> {
    let values = declaration.value();
    let wide = match values {
        [v] => v.ident(),
        _ => None,
    };
    let value = match wide.and_then(|v| {
        syntax::keyword(
            v,
            &["initial", "inherit", "unset", "revert", "revert-layer"],
        )
    }) {
        Some("initial") => CustomSpecified::Invalid,
        Some("inherit" | "unset") => CustomSpecified::Inherit,
        Some("revert" | "revert-layer") => return Ok(None),
        _ => CustomSpecified::Tokens(BudgetShared::new(
            memory,
            syntax::copy_components(values, memory)?,
        )?),
    };
    Ok(Some(CustomDeclaration {
        name: syntax::text(memory, declaration.name())?,
        value,
        important: declaration.important(),
    }))
}
impl CustomSpecified {
    pub(crate) fn try_clone(&self) -> Result<Self, Error> {
        Ok(match self {
            Self::Inherit => Self::Inherit,
            Self::Invalid => Self::Invalid,
            Self::Tokens(tokens) => Self::Tokens(tokens.try_clone()?),
        })
    }
}
impl Pending {
    pub(crate) fn try_clone(&self) -> Result<Self, Error> {
        Ok(Self {
            name: self.name.try_clone()?,
            tokens: self.tokens.try_clone()?,
            sheet: self.sheet,
        })
    }
}
fn copy_value(value: Option<&CustomValue>) -> Result<CustomValue, Error> {
    value
        .and_then(Option::as_ref)
        .map(|tokens| Ok(tokens.try_clone()?))
        .transpose()
}

fn own_bytes(c: &Component) -> usize {
    match c {
        Component::Token(t) => match t {
            Token::Ident(s)
            | Token::Function(s)
            | Token::AtKeyword(s)
            | Token::String(s)
            | Token::Url(s) => s.len() + 1,
            Token::Hash { value, .. } => value.len() + 1,
            Token::Number(n) | Token::Percentage(n) => n.representation.len() + 1,
            Token::Dimension(n, u) => n.representation.len() + u.len() + 1,
            _ => 1,
        },
        Component::Function { name, .. } => name.len() + 2,
        Component::Block { .. } => 2,
    }
}
fn stored_bytes(values: &[Component]) -> usize {
    values
        .iter()
        .map(|c| {
            own_bytes(c)
                + match c {
                    Component::Block { values, .. } | Component::Function { values, .. } => {
                        stored_bytes(values)
                    }
                    _ => 0,
                }
        })
        .sum()
}
/// A dependency: its name's length, charged on each visit, and its position
/// among the element's own names, if it is one.
type Edge = (usize, Option<usize>);
/// Each local name's dependencies, by position, in name order.
type Graph = BudgetVec<BudgetVec<Edge>>;
/// A name's position in a sorted map, by binary search.
fn position<V>(map: &BudgetMap<Text, V>, key: &str) -> Option<usize> {
    let (mut low, mut high) = (0, map.len());
    while low < high {
        let middle = low + (high - low) / 2;
        match map.get_index(middle)?.0.as_str().cmp(key) {
            core::cmp::Ordering::Less => low = middle + 1,
            core::cmp::Ordering::Greater => high = middle,
            core::cmp::Ordering::Equal => return Some(middle),
        }
    }
    None
}
/// References in token order; the caller sorts and dedups them once, so the
/// order they arrive in costs nothing more.
fn dependencies(
    values: &[Component],
    out: &mut BudgetVec<Text>,
    budget: &mut Budget,
) -> Result<(), Error> {
    for c in values {
        budget.charge(own_bytes(c))?;
        match c {
            Component::Function { name, values } => {
                if name.eq_ignore_ascii_case("var") {
                    budget.spend(values.len())?;
                    if let Some((name, _)) = args(values) {
                        out.try_push(syntax::text(&budget.memory, name)?)?;
                    }
                }
                dependencies(values, out, budget)?;
            }
            Component::Block { values, .. } => dependencies(values, out, budget)?,
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn compute(
    local: BudgetMap<Text, CustomSpecified>,
    parent: Option<&CustomProperties>,
    budget: &mut Budget,
) -> Result<CustomProperties, Error> {
    let memory = budget.memory.try_clone()?;
    let inherited = match parent {
        Some(parent) => parent.try_clone()?,
        None => CustomProperties::new(&memory)?,
    };
    if local.is_empty() {
        return Ok(inherited);
    }
    let count = inherited.entries.len()
        + local
            .keys()
            .filter(|name| !inherited.entries.contains_key(*name))
            .count();
    if count > MAX_CUSTOM_PROPERTIES {
        return Err(Error::Limit("MAX_CUSTOM_PROPERTIES"));
    }
    // Everything below is indexed by a name's position in `local`, so the
    // order names are declared, referenced or visited in costs nothing more.
    let mut graph = td_alloc::BudgetVec::with_capacity(&memory, local.len())?;
    for value in local.values() {
        let mut names = BudgetVec::new(&memory)?;
        if let CustomSpecified::Tokens(tokens) = value {
            dependencies(tokens, &mut names, budget)?;
        }
        names.sort_unstable();
        names.dedup();
        let mut edges = td_alloc::BudgetVec::with_capacity(&memory, names.len())?;
        for name in names.iter() {
            edges.try_push((name.len(), position(&local, name)))?;
        }
        graph.try_push(edges)?;
    }
    let cycles = cycles(&local, &graph, budget)?;
    let mut slots = td_alloc::BudgetVec::with_capacity(&memory, local.len())?;
    for _ in 0..local.len() {
        slots.try_push(None)?;
    }
    let mut resolver = Resolver {
        local: &local,
        graph: &graph,
        inherited: &inherited,
        resolved: slots,
        depth: 0,
        cycles,
        budget,
    };
    for index in 0..local.len() {
        resolver.resolve(index)?;
    }
    // In name order, so each insertion appends.
    let mut resolved = td_alloc::BudgetMap::with_capacity(&memory, local.len())?;
    for (name, entry) in local.keys().zip(resolver.resolved) {
        resolved.try_insert(name.try_clone()?, entry.ok_or(Error::InvalidContext)?)?;
    }
    let mut bytes = inherited.bytes;
    for name in resolved.keys() {
        if let Some(old) = inherited.entries.get(name) {
            bytes = bytes
                .checked_sub(name.len() + old.bytes)
                .ok_or(Error::InvalidContext)?;
        }
    }
    for (name, entry) in &resolved {
        bytes = bytes
            .checked_add(name.len() + entry.bytes)
            .filter(|n| *n <= MAX_CUSTOM_BYTES)
            .ok_or(Error::Limit("MAX_CUSTOM_BYTES"))?;
    }
    if resolved
        .iter()
        .all(|(name, entry)| inherited.entries.get(name) == Some(entry))
    {
        return Ok(inherited);
    }
    // Merge the two sorted maps, so each entry lands at the end.
    let mut entries = td_alloc::BudgetMap::with_capacity(&memory, count)?;
    let mut fresh = resolved.into_iter().peekable();
    let mut copies = 0usize;
    for (name, old) in inherited.entries.iter() {
        while let Some((key, entry)) = fresh.next_if(|(key, _)| key < name) {
            entries.try_insert(key, entry)?;
        }
        if let Some((key, entry)) = fresh.next_if(|(key, _)| key == name) {
            entries.try_insert(key, entry)?;
            continue;
        }
        entries.try_insert(name.try_clone()?, old.try_clone()?)?;
        copies += 1;
    }
    for (key, entry) in fresh {
        entries.try_insert(key, entry)?;
    }
    budget.copies = budget.copies.saturating_add(copies);
    Ok(CustomProperties {
        entries: BudgetShared::new(&memory, entries)?,
        drawing: None,
        bytes,
    })
}
struct Resolver<'a> {
    local: &'a BudgetMap<Text, CustomSpecified>,
    graph: &'a Graph,
    inherited: &'a CustomProperties,
    /// By position in `local`.
    resolved: BudgetVec<Option<Entry>>,
    depth: usize,
    cycles: BudgetVec<bool>,
    budget: &'a mut Budget,
}
impl<'a> Resolver<'a> {
    fn inherited(&self, name: &str) -> Result<Entry, Error> {
        self.inherited
            .entries
            .get(name)
            .map_or(Ok(Entry::INVALID), Entry::try_clone)
    }
    fn resolve(&mut self, index: usize) -> Result<(), Error> {
        let local = self.local;
        let (name, raw) = local.get_index(index).ok_or(Error::InvalidContext)?;
        self.budget.charge(name.len())?;
        if self
            .resolved
            .get(index)
            .ok_or(Error::InvalidContext)?
            .is_some()
        {
            return Ok(());
        }
        let entry = if self.cycles.get(index).copied().unwrap_or(false) {
            Entry::INVALID
        } else {
            self.compute(index, name, raw)?
        };
        *self.resolved.get_mut(index).ok_or(Error::InvalidContext)? = Some(entry);
        Ok(())
    }
    fn compute(
        &mut self,
        index: usize,
        name: &'a Text,
        raw: &'a CustomSpecified,
    ) -> Result<Entry, Error> {
        let entry = match raw {
            CustomSpecified::Invalid => Entry::INVALID,
            CustomSpecified::Inherit => self.inherited(name)?,
            CustomSpecified::Tokens(tokens) => {
                if self.depth == MAX_VARIABLE_DEPTH {
                    return Err(Error::Limit("MAX_VARIABLE_DEPTH"));
                }
                self.depth += 1;
                let graph = self.graph;
                for &(bytes, target) in graph.get(index).ok_or(Error::InvalidContext)?.iter() {
                    match target {
                        Some(target) => self.resolve(target)?,
                        None => self.budget.charge(bytes)?,
                    }
                }
                let resolved = &self.resolved;
                let inherited = &self.inherited.entries;
                let local = self.local;
                let expanded = expand(tokens, 0, self.budget, &|key| {
                    position(local, key)
                        .and_then(|at| resolved.get(at))
                        .and_then(Option::as_ref)
                        .or_else(|| inherited.get(key))
                        .and_then(|entry| entry.value.as_ref().map(|tokens| &***tokens))
                })?;
                let result = match expanded {
                    None => Entry::INVALID,
                    Some(tokens) => {
                        let wide = match syntax::trim(&tokens) {
                            [c] => c.ident(),
                            _ => None,
                        };
                        match wide.and_then(|v| {
                            syntax::keyword(
                                v,
                                &["initial", "revert", "revert-layer", "inherit", "unset"],
                            )
                        }) {
                            Some("initial" | "revert" | "revert-layer") => Entry::INVALID,
                            Some("inherit" | "unset") => inherited
                                .get(name)
                                .map_or(Ok(Entry::INVALID), Entry::try_clone)?,
                            _ => Entry::new(Some(BudgetShared::new(&self.budget.memory, tokens)?)),
                        }
                    }
                };
                self.depth -= 1;
                result
            }
        };
        Ok(entry)
    }
}

pub(crate) fn substitute(
    values: &[Component],
    custom: Option<&CustomProperties>,
    budget: &mut Budget,
) -> Result<Option<BudgetVec<Component>>, Error> {
    expand(values, 0, budget, &|key| custom?.get(key))
}
fn copy_values(
    values: &[Component],
    depth: usize,
    budget: &mut Budget,
) -> Result<BudgetVec<Component>, Error> {
    let mut out = BudgetVec::new(&budget.memory)?;
    for c in values {
        budget.charge(own_bytes(c))?;
        let value = match c {
            Component::Block { kind, values } => {
                if depth == MAX_NESTING {
                    return Err(Error::Limit("MAX_NESTING"));
                }
                Component::Block {
                    kind: *kind,
                    values: copy_values(values, depth + 1, budget)?,
                }
            }
            Component::Function { name, values } => {
                if depth == MAX_NESTING {
                    return Err(Error::Limit("MAX_NESTING"));
                }
                Component::Function {
                    name: name.try_clone()?,
                    values: copy_values(values, depth + 1, budget)?,
                }
            }
            _ => c.try_clone()?,
        };
        out.try_push(value)?;
    }
    Ok(out)
}
fn expand<'a, F: Fn(&str) -> Option<&'a [Component]>>(
    values: &[Component],
    depth: usize,
    budget: &mut Budget,
    lookup: &F,
) -> Result<Option<BudgetVec<Component>>, Error> {
    let mut out = BudgetVec::new(&budget.memory)?;
    for c in values {
        budget.charge(own_bytes(c))?;
        match c {
            Component::Function { name, values } if name.eq_ignore_ascii_case("var") => {
                budget.spend(values.len())?;
                let Some((name, fallback)) = args(values) else {
                    return Ok(None);
                };
                budget.charge(name.len())?;
                // Each comparison in a binary search can read the key.
                budget.spend(
                    name.len()
                        .saturating_mul(MAX_CUSTOM_PROPERTIES.ilog2() as usize + 1),
                )?;
                if let Some(tokens) = lookup(name) {
                    for value in copy_values(tokens, depth, budget)? {
                        out.try_push(value)?;
                    }
                } else if let Some(fallback) = fallback {
                    if depth == MAX_NESTING {
                        return Err(Error::Limit("MAX_NESTING"));
                    }
                    let Some(expanded) = expand(fallback, depth + 1, budget, lookup)? else {
                        return Ok(None);
                    };
                    for value in expanded {
                        out.try_push(value)?;
                    }
                } else {
                    return Ok(None);
                }
            }
            Component::Function { name, values } => {
                if depth == MAX_NESTING {
                    return Err(Error::Limit("MAX_NESTING"));
                }
                let Some(values) = expand(values, depth + 1, budget, lookup)? else {
                    return Ok(None);
                };
                out.try_push(Component::Function {
                    name: name.try_clone()?,
                    values,
                })?;
            }
            Component::Block { kind, values } => {
                if depth == MAX_NESTING {
                    return Err(Error::Limit("MAX_NESTING"));
                }
                let Some(values) = expand(values, depth + 1, budget, lookup)? else {
                    return Ok(None);
                };
                out.try_push(Component::Block {
                    kind: *kind,
                    values,
                })?;
            }
            _ => out.try_push(c.try_clone()?)?,
        }
    }
    Ok(Some(out))
}

const UNVISITED: usize = usize::MAX;
struct Scc {
    indices: BudgetVec<usize>,
    low: BudgetVec<usize>,
    next: usize,
    stack: BudgetVec<usize>,
    on_stack: BudgetVec<bool>,
    cyclic: BudgetVec<bool>,
}
/// Which local names lie on a reference cycle, by position.
fn cycles(
    local: &BudgetMap<Text, CustomSpecified>,
    graph: &Graph,
    budget: &mut Budget,
) -> Result<BudgetVec<bool>, Error> {
    let count = local.len();
    let mut state = Scc {
        indices: BudgetVec::filled(&budget.memory, count, UNVISITED)?,
        low: BudgetVec::filled(&budget.memory, count, UNVISITED)?,
        next: 0,
        stack: BudgetVec::new(&budget.memory)?,
        on_stack: BudgetVec::filled(&budget.memory, count, false)?,
        cyclic: BudgetVec::filled(&budget.memory, count, false)?,
    };
    for node in 0..count {
        if state.indices.get(node) == Some(&UNVISITED) {
            visit(node, local, graph, &mut state, budget, 0)?;
        }
    }
    Ok(state.cyclic)
}
fn set<T>(values: &mut BudgetVec<T>, at: usize, value: T) -> Result<(), Error> {
    *values.get_mut(at).ok_or(Error::InvalidContext)? = value;
    Ok(())
}
fn visit(
    node: usize,
    local: &BudgetMap<Text, CustomSpecified>,
    graph: &Graph,
    state: &mut Scc,
    budget: &mut Budget,
    depth: usize,
) -> Result<(), Error> {
    if depth == MAX_VARIABLE_DEPTH {
        return Err(Error::Limit("MAX_VARIABLE_DEPTH"));
    }
    let (name, _) = local.get_index(node).ok_or(Error::InvalidContext)?;
    budget.charge(name.len())?;
    let index = state.next;
    state.next += 1;
    let mut low = index;
    set(&mut state.indices, node, index)?;
    state.stack.try_push(node)?;
    set(&mut state.on_stack, node, true)?;
    let edges = graph.get(node).ok_or(Error::InvalidContext)?;
    for &(bytes, target) in edges.iter() {
        budget.charge(bytes)?;
        let Some(dep) = target else {
            continue;
        };
        let seen = *state.indices.get(dep).ok_or(Error::InvalidContext)?;
        if seen == UNVISITED {
            visit(dep, local, graph, state, budget, depth + 1)?;
            low = low.min(*state.low.get(dep).ok_or(Error::InvalidContext)?);
        } else if state.on_stack.get(dep) == Some(&true) {
            low = low.min(seen);
        }
    }
    set(&mut state.low, node, low)?;
    if low == index {
        // The component is the top of the stack, down to this node.
        let start = state
            .stack
            .iter()
            .rposition(|member| *member == node)
            .ok_or(Error::InvalidContext)?;
        let cyclic =
            state.stack.len() - start > 1 || edges.iter().any(|&(_, target)| target == Some(node));
        while state.stack.len() > start {
            let member = state.stack.pop().ok_or(Error::InvalidContext)?;
            set(&mut state.on_stack, member, false)?;
            if cyclic {
                set(&mut state.cyclic, member, true)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
// Inline so its generated fixtures stay outside the scanned test file.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod entry_tests {
    use crate::test_tree::{tree, Handle};
    use crate::{ComputeStats, Origin, StyleSet};
    #[test]
    fn whole_value_lookups_charge_values_and_keep_empty_distinct_from_missing() {
        use super::Budget;
        use crate::syntax::parse_components;
        let memory = crate::memory().unwrap();
        let nodes = tree();
        let root = Handle {
            nodes: &nodes,
            index: 2,
        };
        let set = StyleSet::new(&[(
            Origin::Author,
            "div{--a:blue;--empty:;--bad:initial;--big:abcdefghijklmnop}",
        )])
        .unwrap();
        let custom = set
            .compute(&root, None, 16.0, "")
            .unwrap()
            .custom_properties()
            .unwrap();

        for (text, expected) in [
            ("var(--A, var(--bad, var(--a)))", Some("blue")),
            ("var(--a,red)", Some("blue")),
            ("var(--empty, red)", Some("")),
            ("var(--bad,)", Some("")),
            ("var(--missing)", None),
            ("var(bad,red)", None),
            ("var(--a,var(bad))", None),
            ("var(--a,!)", None),
        ] {
            let input = parse_components(text).unwrap();
            let got = Budget::limited(&memory, usize::MAX)
                .unwrap()
                .resolve(Some(&custom), input.value())
                .unwrap();
            let expected = expected.map(|s| parse_components(s).unwrap());
            assert_eq!(
                match &got {
                    super::Substitution::Tokens(s) => Some(crate::syntax::trim(s)),
                    super::Substitution::Unchanged => Some(input.value().as_slice()),
                    super::Substitution::Invalid => None,
                },
                expected.as_ref().map(|s| s.value().as_slice()),
                "{text}"
            );
        }

        let input = parse_components("var(--big)").unwrap();
        let mut work = Budget::limited(&memory, usize::MAX).unwrap();
        assert!(matches!(
            work.resolve(Some(&custom), input.value()).unwrap(),
            super::Substitution::Tokens(_)
        ));
        assert!(work.spent() >= 16);
        let mut limited = Budget::limited(&memory, work.spent() - 1).unwrap();
        assert!(matches!(
            limited.resolve(Some(&custom), input.value()),
            Err(crate::Error::Limit("MAX_SUBSTITUTION_WORK"))
        ));
    }

    #[test]
    fn overlay_charges_for_merging_the_parent_only_with_a_winner() {
        use crate::syntax::parse_declarations;
        let memory = crate::memory().unwrap();
        let declarations = parse_declarations("--a:blue;--b:red").unwrap();
        let parent = super::Budget::limited(&memory, usize::MAX)
            .unwrap()
            .overlay(None, declarations.value())
            .unwrap();
        let merge = parent.bytes + parent.entries.len();
        for (changes, extra) in [("--c:lime", merge), ("--c:var(invalid)", 0), ("", 0)] {
            let declarations = parse_declarations(changes).unwrap();
            let mut own = super::Budget::limited(&memory, usize::MAX).unwrap();
            own.overlay(None, declarations.value()).unwrap();
            let total = own.spent() + extra;
            let mut exact = super::Budget::limited(&memory, total).unwrap();
            let result = exact.overlay(Some(&parent), declarations.value()).unwrap();
            assert_eq!(exact.spent(), total);
            assert!(result.get("--a").is_some());
            if extra != 0 {
                let mut short = super::Budget::limited(&memory, total - 1).unwrap();
                assert!(matches!(
                    short.overlay(Some(&parent), declarations.value()),
                    Err(crate::Error::Limit("MAX_SUBSTITUTION_WORK"))
                ));
                assert_eq!(short.spent(), total);
            }
        }
    }

    #[test]
    fn charge_nested_and_invalid_fallback_inspection_before_the_scan() {
        let memory = td_alloc::Budget::new(1 << 20).unwrap();
        let custom = super::CustomProperties::new(&memory).unwrap();
        for end in ["!", ""] {
            let text = format!("var(--a, f([{}]), {end})", "x ".repeat(256));
            let input = crate::syntax::parse_components(&text).unwrap();
            let mut budget = super::Budget::limited(&memory, 64).unwrap();
            assert!(
                matches!(
                    budget.resolve(Some(&custom), input.value()),
                    Err(crate::Error::Limit("MAX_SUBSTITUTION_WORK"))
                ),
                "{end}"
            );
            assert!(budget.spent() > 64);
        }
    }

    #[test]
    fn overrides_keep_entry_bytes_and_changed_maps_count_their_copies() {
        let nodes = tree();
        let element = |index| Handle {
            nodes: &nodes,
            index,
        };
        let set = StyleSet::new(&[(
            Origin::Author,
            &format!(
                "div{{--a:{};--b:2;--c:3}}p{{--a:1;--d:4}}",
                "x ".repeat(500)
            ),
        )])
        .unwrap();
        let parent = set.compute(&element(2), None, 16.0, "").unwrap();
        let mut stats = ComputeStats::default();
        let child = set
            .compute_with_stats(&element(3), Some(&parent), 16.0, "", &mut stats)
            .unwrap();
        // The override replaces the inherited value's bytes; only --b and --c
        // are copied from the parent.
        assert_eq!(stats.custom_copies, 2);
        let small = "--a".len() + 2 + 2 * ("--b".len() + 2);
        assert_eq!(child.custom.bytes, small + "--d".len() + 2);
        assert_eq!(
            child
                .custom
                .entries
                .keys()
                .map(|k| k.as_str())
                .collect::<Vec<_>>(),
            ["--a", "--b", "--c", "--d"]
        );
        let unchanged = set
            .compute_with_stats(&element(4), Some(&parent), 16.0, "", &mut stats)
            .unwrap();
        assert_eq!(stats.custom_copies, 0);
        assert!(std::ptr::eq(
            &*unchanged.custom.entries,
            &*parent.custom.entries
        ));
    }
}
