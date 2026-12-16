use super::*;

struct Edge {
    specifier: BudgetVec<u16>,
    target: usize,
}
struct Unit<'a> {
    url: &'a str,
    source: Option<&'a [u8]>,
    edges: BudgetVec<Edge>,
}
pub(super) struct Graph<'a> {
    shared: bool,
    units: BudgetVec<Unit<'a>>,
}
impl<'a> Graph<'a> {
    pub(super) fn read(input: &mut Read<'a>, b: &Budget) -> Result<Self> {
        let shared = input.flag()?;
        let n = input.word()?;
        if n > MAX_UNITS {
            return Err(BAD);
        }
        let mut units = td_alloc::BudgetVec::with_capacity(b, n)?;
        for _ in 0..n {
            let url = input.text()?;
            let source = if input.flag()? {
                Some(input.string()?)
            } else {
                None
            };
            let len = input.word()?;
            if len > MAX_PER_UNIT {
                return Err(BAD);
            }
            let mut edges = td_alloc::BudgetVec::with_capacity(b, len)?;
            for _ in 0..len {
                edges.try_push(Edge {
                    specifier: input.units(b)?,
                    target: input.word()?,
                })?;
            }
            units.try_push(Unit { url, source, edges })?;
        }
        Ok(Self { units, shared })
    }
}
impl ModuleLoader for Graph<'_> {
    fn shared(&self) -> bool {
        self.shared
    }
    fn url(&self, id: usize) -> Option<&str> {
        Some(self.units.get(id)?.url)
    }
    fn source(&self, id: usize) -> Option<&[u8]> {
        self.units.get(id)?.source
    }
    fn resolve(&self, id: usize, specifier: &[u16]) -> Option<usize> {
        let edges = &self.units.get(id)?.edges;
        let i = edges
            .binary_search_by(|e| e.specifier.as_slice().cmp(specifier))
            .ok()?;
        Some(edges.get(i)?.target)
    }
}
