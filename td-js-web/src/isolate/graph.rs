use super::*;

struct Edge {
    specifier: BudgetVec<u16>,
    target: usize,
}
struct Unit {
    url: td_alloc::BudgetString,
    source: Option<Bytes>,
    edges: BudgetVec<Edge>,
}

pub(super) struct Graph {
    pub(super) shared: bool,
    units: BudgetVec<Option<Unit>>,
    remaining: usize,
}

impl Graph {
    pub(super) fn new(b: &Budget) -> Result<Self> {
        Ok(Self {
            shared: false,
            units: BudgetVec::new(b)?,
            remaining: 0,
        })
    }

    pub(super) fn read_unit(&mut self, input: &mut Read<'_>) -> Result<()> {
        if self.remaining != 0 || input.word()? != self.units.len() {
            return Err(BAD);
        }
        let b = self.units.budget();
        let url = td_alloc::BudgetString::copy(b, input.text()?)?;
        let loaded = input.flag()?;
        let size = input.word()?;
        let len = input.word()?;
        // HTML decoding can grow an inline body. Let the engine report a
        // source over its limit as a syntax error, just as in a local realm.
        if !loaded && size != 0 || len > MAX_PER_UNIT {
            return Err(BAD);
        }
        let mut edges = td_alloc::BudgetVec::with_capacity(b, len)?;
        for _ in 0..len {
            edges.try_push(Edge {
                specifier: input.units(b)?,
                target: input.word()?,
            })?;
        }
        let source = if loaded {
            Some(td_alloc::BudgetVec::with_capacity(b, size)?)
        } else {
            None
        };
        self.units.try_push(Some(Unit { url, source, edges }))?;
        self.remaining = size;
        Ok(())
    }

    pub(super) fn body(&mut self, data: &[u8]) -> Result<()> {
        let remaining = self.remaining.checked_sub(data.len()).ok_or(BAD)?;
        let unit = self.units.last_mut().and_then(Option::as_mut).ok_or(BAD)?;
        unit.source
            .as_mut()
            .ok_or(BAD)?
            .try_extend_from_slice(data)?;
        self.remaining = remaining;
        Ok(())
    }

    pub(super) fn complete(&self) -> Result<()> {
        if self.remaining != 0 {
            return Err(BAD);
        }
        Ok(())
    }

    pub(super) fn retain(&mut self, flags: &[u8]) {
        for (id, unit) in self.units.iter_mut().enumerate() {
            if flags.get(id) != Some(&1) {
                *unit = None;
            }
        }
    }
}

impl ModuleLoader for Graph {
    fn shared(&self) -> bool {
        self.shared
    }
    fn url(&self, id: usize) -> Option<&str> {
        Some(self.units.get(id)?.as_ref()?.url.as_str())
    }
    fn source(&self, id: usize) -> Option<&[u8]> {
        self.units.get(id)?.as_ref()?.source.as_deref()
    }
    fn resolve(&self, id: usize, specifier: &[u16]) -> Option<usize> {
        let edges = &self.units.get(id)?.as_ref()?.edges;
        let i = edges
            .binary_search_by(|e| e.specifier.as_slice().cmp(specifier))
            .ok()?;
        Some(edges.get(i)?.target)
    }
}
