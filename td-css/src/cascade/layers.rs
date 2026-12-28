//! Layer declarations are collected in source order. Interning after
//! sheet admission makes a refused sheet a simple truncate.
use super::{Origin, Rule};
use crate::syntax::{self, Component, Text};
use crate::Error;
use td_alloc::{Budget, BudgetVec};

pub(super) const ROOT: u32 = u32::MAX;

/// One outer-to-inner step on a gathered import path. The caller gives
/// each sheet a distinct number, shared across all of its descendants.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImportScope<'a> {
    pub parent: u32,
    pub child: u32,
    /// Zero-based import ordinal in the parent, counting failed loads.
    pub ordinal: u32,
    /// None for a plain import, empty for an anonymous layer.
    pub layer: Option<&'a str>,
}

fn valid(parts: &[Component]) -> bool {
    !parts.len().is_multiple_of(2)
        && parts.iter().enumerate().all(|(i, c)| {
            if i % 2 == 1 {
                return c.delim('.');
            }
            c.ident().is_some_and(|name| {
                syntax::keyword(
                    name,
                    &[
                        "initial",
                        "inherit",
                        "unset",
                        "revert",
                        "revert-layer",
                        "default",
                    ],
                )
                .is_none()
            })
        })
}

/// A single dotted layer name as written inside an import's layer().
pub fn valid_layer_name(raw: &str, memory: &Budget) -> Result<bool, Error> {
    let path = syntax::components(raw, memory, syntax::Bom::Keep)?;
    Ok(valid(syntax::trim(path.value())))
}

struct Node {
    origin: Origin,
    parent: u32,
    depth: u32,
    name: Option<Text>,
    canonical: u32,
    position: (u32, u32),
    first: u32,
    next: u32,
    rank: u32,
}
struct Entered {
    origin: Origin,
    parent: u32,
    child: u32,
    id: u32,
    ordinal: u32,
    start: u32,
}

/// An unsuccessful import still declares its named layer when the
/// conditions hold. Count import statements in the parent's own parse.
#[derive(Default)]
pub(super) struct Header {
    imports: u32,
    cursor: usize,
    ended: bool,
}
impl Header {
    fn accepts(&mut self, rule: &syntax::Rule) -> bool {
        if self.ended {
            return false;
        }
        let name = rule.name.as_deref().unwrap_or_default();
        if rule.block.is_some() {
            self.ended = true;
        } else if name.eq_ignore_ascii_case("import") {
            self.imports += 1;
            return true;
        } else if self.imports != 0
            || !(name.eq_ignore_ascii_case("charset") || name.eq_ignore_ascii_case("layer"))
        {
            self.ended = true;
        }
        false
    }
}

pub(super) struct Layers {
    nodes: BudgetVec<Node>,
    entered: BudgetVec<Entered>,
    pub faces: BudgetVec<(u8, u32)>,
    current: Option<(u32, u32)>,
    before: Option<(u32, u32)>,
}
impl Layers {
    pub fn new(memory: &Budget) -> Result<Self, Error> {
        Ok(Self {
            nodes: BudgetVec::new(memory)?,
            current: None,
            before: None,
            entered: BudgetVec::new(memory)?,
            faces: BudgetVec::new(memory)?,
        })
    }
    pub fn mark(&self) -> (usize, usize) {
        (self.nodes.len(), self.entered.len())
    }
    pub fn rollback(&mut self, mark: (usize, usize), faces: usize) {
        self.nodes.truncate(mark.0);
        self.entered.truncate(mark.1);
        self.faces.truncate(faces);
    }
    fn record(&mut self, origin: Origin, parent: u32, name: Option<Text>) -> Result<u32, Error> {
        // At most one node per input token.
        let id = u32::try_from(self.nodes.len()).map_err(|_| Error::InvalidContext)?;
        let depth = self.nodes.get(parent as usize).map_or(0, |p| p.depth + 1);
        self.nodes.try_push(Node {
            origin,
            parent,
            depth,
            name,
            canonical: id,
            position: self.before.unwrap_or((id, ROOT)),
            first: ROOT,
            next: ROOT,
            rank: 0,
        })?;
        Ok(id)
    }
    fn path(&mut self, origin: Origin, mut parent: u32, parts: &[Component]) -> Result<u32, Error> {
        for c in parts.iter().step_by(2) {
            let name = c.ident_owned().ok_or(Error::InvalidContext)?.try_clone()?;
            parent = self.record(origin, parent, Some(name))?;
        }
        Ok(parent)
    }
    pub fn declare(
        &mut self,
        origin: Origin,
        parent: u32,
        prelude: &[Component],
        statement: bool,
        active: bool,
    ) -> Result<Option<u32>, Error> {
        let parts = syntax::trim(prelude);
        if statement {
            let paths = || parts.split(|c| c.delim(',')).map(syntax::trim);
            if active && paths().all(valid) {
                for path in paths() {
                    self.path(origin, parent, path)?;
                }
            }
            return Ok(None);
        }
        if !parts.is_empty() && !valid(parts) {
            return Ok(None);
        }
        Ok(Some(if !active {
            parent
        } else if parts.is_empty() {
            self.record(origin, parent, None)?
        } else {
            self.path(origin, parent, parts)?
        }))
    }

    pub fn import_rule(
        &mut self,
        origin: Origin,
        id: u32,
        rule: &syntax::Rule,
        environment: &crate::conditions::Environment,
        memory: &Budget,
    ) -> Result<(), Error> {
        use syntax::Token;
        let Some((url, tail)) = syntax::trim(&rule.prelude).split_first() else {
            return Ok(());
        };
        match url {
            Component::Token(Token::Url(_) | Token::String(_)) => {}
            Component::Function { name, values }
                if name.eq_ignore_ascii_case("url")
                    && matches!(syntax::trim(values), [Component::Token(Token::String(_))]) => {}
            _ => return Ok(()),
        }
        let Some((Component::Function { name, values }, media)) = syntax::trim(tail).split_first()
        else {
            return Ok(());
        };
        let path = syntax::trim(values);
        if name.eq_ignore_ascii_case("layer")
            && valid(path)
            && !matches!(syntax::trim(media).first(),Some(Component::Function{name,..}) if name.eq_ignore_ascii_case("supports"))
        {
            match crate::conditions::media(media, environment, memory) {
                Ok(true) => {
                    self.path(origin, id, path)?;
                }
                // A refused import condition cannot discard the parent's rules.
                Ok(false) | Err(Error::Limit(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    // A sheet follows all of its imports in the input. Place order
    // statements and failed import names ahead of the next imported
    // subtree, using outer declarations first at a shared boundary.
    pub fn at_import(&mut self, origin: Origin, header: &mut Header, rule: &syntax::Rule) -> bool {
        let ordinal = header.imports;
        let imported = header.accepts(rule);
        self.before = self.current.and_then(|(sheet, depth)| {
            if !header.ended {
                while let Some(entry) = self.entered.get(header.cursor) {
                    if entry.origin == origin && entry.parent == sheet && entry.ordinal >= ordinal {
                        return Some((entry.start, depth));
                    }
                    header.cursor += 1;
                }
            }
            None
        });
        imported
    }

    pub fn imports(
        &mut self,
        origin: Origin,
        sheet: Option<u32>,
        chain: &[ImportScope<'_>],
        memory: &Budget,
    ) -> Result<u32, Error> {
        self.current = sheet.map(|n| (n, chain.len() as u32));
        self.before = None;
        let mut id = ROOT;
        for scope in chain {
            // Validate the exact same input in the set and in an
            // isolated retry, even if a sibling used this path.
            let path = scope
                .layer
                .filter(|s| !s.is_empty())
                .map(|s| syntax::components(s, memory, syntax::Bom::Keep))
                .transpose()?;
            let parts = path.as_ref().map(|p| syntax::trim(p.value()));
            if parts.is_some_and(|p| !valid(p)) {
                return Err(Error::InvalidContext);
            }
            if let Some(saved) = self
                .entered
                .iter()
                .find(|e| e.child == scope.child && e.origin == origin)
            {
                id = saved.id;
                continue;
            }
            let start = self.nodes.len() as u32;
            if let Some(parts) = parts {
                id = self.path(origin, id, parts)?;
            } else if scope.layer.is_some() {
                id = self.record(origin, id, None)?;
            }
            self.entered.try_push(Entered {
                origin,
                parent: scope.parent,
                child: scope.child,
                ordinal: scope.ordinal,
                start,
                id,
            })?;
        }
        Ok(id)
    }
    fn get(&self, id: u32) -> Result<&Node, Error> {
        self.nodes.get(id as usize).ok_or(Error::InvalidContext)
    }
    fn get_mut(&mut self, id: u32) -> Result<&mut Node, Error> {
        self.nodes.get_mut(id as usize).ok_or(Error::InvalidContext)
    }
    fn rank(&self, id: u32) -> Result<u32, Error> {
        if id == ROOT {
            return Ok(ROOT);
        }
        Ok(self.get(self.get(id)?.canonical)?.rank)
    }

    // Resolve each name against its already unified parent. A wide
    // statement costs a sort, never a linear search per sibling.
    fn resolve(&mut self, memory: &Budget) -> Result<(), Error> {
        let mut ids = td_alloc::BudgetVec::with_capacity(memory, self.nodes.len())?;
        for n in self.nodes.iter() {
            ids.try_push(n.canonical)?;
        }
        ids.sort_unstable_by_key(|&id| self.nodes.get(id as usize).map(|n| n.depth));
        let mut rest: &mut [u32] = &mut ids;
        while let Some(&first) = rest.first() {
            let d = self.get(first)?.depth;
            let count = rest
                .iter()
                .take_while(|&&i| self.nodes.get(i as usize).is_some_and(|n| n.depth == d))
                .count();
            let (level, tail) = rest
                .split_at_mut_checked(count)
                .ok_or(Error::InvalidContext)?;
            rest = tail;
            for &id in level.iter() {
                let parent = self.get(id)?.parent;
                if parent != ROOT {
                    self.get_mut(id)?.parent = self.get(parent)?.canonical;
                }
            }
            {
                let key = |id: u32| {
                    self.nodes
                        .get(id as usize)
                        .map(|n| (n.origin.rank(false), n.parent, n.name.as_ref(), n.position))
                };
                level.sort_unstable_by(|&a, &b| key(a).cmp(&key(b)).then(a.cmp(&b)));
            }
            let mut previous = None;
            for &id in level.iter() {
                if let Some(prev) = previous {
                    let a = self.get(prev)?;
                    let b = self.get(id)?;
                    if a.origin == b.origin
                        && a.parent == b.parent
                        && a.name.is_some()
                        && a.name == b.name
                    {
                        self.get_mut(id)?.canonical = a.canonical;
                    }
                }
                previous = Some(id);
            }
        }

        // Postorder gives declarations in a parent higher normal
        // priority than all its sublayers. Dotted names need no recursion.
        let mut first = ROOT;
        ids.sort_unstable_by_key(|&id| self.nodes.get(id as usize).map(|n| (n.position, id)));
        for &id in ids.iter().rev() {
            let node = self.get(id)?;
            if node.canonical != id {
                continue;
            }
            let parent = node.parent;
            let next = if parent == ROOT {
                core::mem::replace(&mut first, id)
            } else {
                core::mem::replace(&mut self.get_mut(parent)?.first, id)
            };
            self.get_mut(id)?.next = next;
        }
        let mut at = first;
        let mut rank = 0;
        while at != ROOT {
            let child = core::mem::replace(&mut self.get_mut(at)?.first, ROOT);
            if child != ROOT {
                at = child;
            } else {
                let node = self.get_mut(at)?;
                node.rank = rank;
                rank += 1;
                at = if node.next == ROOT {
                    node.parent
                } else {
                    node.next
                };
            }
        }
        Ok(())
    }

    pub fn finish(
        mut self,
        rules: &mut [Rule],
        faces: &mut [crate::fonts::FontFace],
        memory: &Budget,
    ) -> Result<(), Error> {
        if !self.nodes.is_empty() {
            self.resolve(memory)?;
            for rule in rules {
                rule.layer = self.rank(rule.layer)?;
            }
        }
        // At most MAX_FONT_FACES. Stable insertion preserves source order.
        for i in 0..faces.len() {
            let (origin, id) = self.faces.get(i).copied().ok_or(Error::InvalidContext)?;
            let key = (origin, self.rank(id)?);
            let at = self
                .faces
                .get(..i)
                .ok_or(Error::InvalidContext)?
                .partition_point(|k| *k <= key);
            *self.faces.get_mut(i).ok_or(Error::InvalidContext)? = key;
            self.faces
                .get_mut(at..=i)
                .ok_or(Error::InvalidContext)?
                .rotate_right(1);
            faces
                .get_mut(at..=i)
                .ok_or(Error::InvalidContext)?
                .rotate_right(1);
        }
        Ok(())
    }
}
