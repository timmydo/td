use crate::selectors::{
    attribute, checked, html_space, Element, IndexKey, MatchBudget, PseudoElement, SelectorList,
};
use crate::syntax::Text;
use crate::Error;
use td_alloc::{Budget, BudgetVec};

pub const MAX_INDEX_ENTRIES: usize = 262_144;
/// What an element selects: itself, then its pseudo-elements, each with
/// buckets of its own, so an element's own cascade never gathers a rule
/// that selects only a pseudo-element. Its length is the number of bucket
/// sets `RuleIndex` holds, read by position through `slot`.
const TARGETS: [Option<PseudoElement>; 3] = [
    None,
    Some(PseudoElement::Before),
    Some(PseudoElement::After),
];
fn slot(target: Option<PseudoElement>) -> usize {
    match target {
        None => 0,
        Some(PseudoElement::Before) => 1,
        Some(PseudoElement::After) => 2,
    }
}
#[derive(Clone, Copy)]
struct BucketMark {
    ids: usize,
    classes: usize,
    tags: usize,
    universal: usize,
}
#[derive(Clone, Copy)]
pub(super) struct Mark {
    buckets: [BucketMark; 3],
    entries: usize,
}
#[derive(Debug)]
struct Buckets {
    ids: BudgetVec<(Text, usize)>,
    classes: BudgetVec<(Text, usize)>,
    tags: BudgetVec<(Text, usize)>,
    universal: BudgetVec<usize>,
}
#[derive(Debug)]
pub(super) struct RuleIndex {
    /// By `slot`: the element's own buckets, then its pseudo-elements'.
    buckets: [Buckets; 3],
    /// Every bucket's entries together, against MAX_INDEX_ENTRIES.
    entries: usize,
}
impl Buckets {
    fn new(memory: &Budget) -> Result<Self, Error> {
        Ok(Self {
            ids: BudgetVec::new(memory)?,
            classes: BudgetVec::new(memory)?,
            tags: BudgetVec::new(memory)?,
            universal: BudgetVec::new(memory)?,
        })
    }
    fn mark(&self) -> BucketMark {
        BucketMark {
            ids: self.ids.len(),
            classes: self.classes.len(),
            tags: self.tags.len(),
            universal: self.universal.len(),
        }
    }
    fn rollback(&mut self, mark: BucketMark) {
        self.ids.truncate(mark.ids);
        self.classes.truncate(mark.classes);
        self.tags.truncate(mark.tags);
        self.universal.truncate(mark.universal);
    }
    fn is_empty(&self) -> bool {
        self.ids.is_empty()
            && self.classes.is_empty()
            && self.tags.is_empty()
            && self.universal.is_empty()
    }
    #[cfg(test)]
    fn spare_bytes(&self) -> usize {
        fn spare<T>(values: &BudgetVec<T>) -> usize {
            (values.capacity() - values.len()) * core::mem::size_of::<T>()
        }
        spare(&self.ids) + spare(&self.classes) + spare(&self.tags) + spare(&self.universal)
    }
}
impl RuleIndex {
    pub(super) fn new(memory: &Budget) -> Result<Self, Error> {
        Ok(Self {
            buckets: [
                Buckets::new(memory)?,
                Buckets::new(memory)?,
                Buckets::new(memory)?,
            ],
            entries: 0,
        })
    }
    /// The rule's keys for each target any of its members selects.
    pub(super) fn admit_rule(
        &mut self,
        rule: usize,
        selectors: &SelectorList,
    ) -> Result<(), Error> {
        for target in TARGETS {
            let buckets = self
                .buckets
                .get_mut(slot(target))
                .ok_or(Error::InvalidContext)?;
            for key in selectors.index_keys(target)? {
                if self.entries == MAX_INDEX_ENTRIES {
                    return Err(Error::Limit("MAX_INDEX_ENTRIES"));
                }
                self.entries += 1;
                let (map, name) = match key {
                    IndexKey::Id(name) => (&mut buckets.ids, name),
                    IndexKey::Class(name) => (&mut buckets.classes, name),
                    IndexKey::Tag(name) => (&mut buckets.tags, name),
                    IndexKey::Universal => {
                        buckets.universal.try_push(rule)?;
                        continue;
                    }
                };
                map.try_push((name.try_clone()?, rule))?;
            }
        }
        Ok(())
    }
    /// Entries are appended until finish, so a mark is their lengths.
    pub(super) fn mark(&self) -> Mark {
        let [a, b, c] = &self.buckets;
        Mark {
            buckets: [a.mark(), b.mark(), c.mark()],
            entries: self.entries,
        }
    }
    /// Drops what was admitted after `mark`; capacity is kept.
    pub(super) fn rollback(&mut self, mark: Mark) {
        for (buckets, mark) in self.buckets.iter_mut().zip(mark.buckets) {
            buckets.rollback(mark);
        }
        self.entries = mark.entries;
    }
    /// Whether any rule selects `target`.
    pub(super) fn selects(&self, target: Option<PseudoElement>) -> bool {
        self.buckets
            .get(slot(target))
            .is_some_and(|b| !b.is_empty())
    }
    /// Rules every element is tested against.
    #[cfg(test)]
    pub(super) fn universal_count(&self) -> usize {
        self.buckets.first().map_or(0, |b| b.universal.len())
    }
    #[cfg(test)]
    pub(super) fn spare_bytes(&self) -> usize {
        self.buckets.iter().map(Buckets::spare_bytes).sum()
    }
    pub(super) fn finish(&mut self) {
        for buckets in &mut self.buckets {
            for entries in [&mut buckets.ids, &mut buckets.classes, &mut buckets.tags] {
                entries.sort_unstable_by(|left, right| {
                    left.0.cmp(&right.0).then(left.1.cmp(&right.1))
                });
            }
        }
    }
    /// The rules that may select `element`, or its `target` pseudo-element.
    pub(super) fn candidates<E: Element>(
        &self,
        element: &E,
        target: Option<PseudoElement>,
        budget: &mut MatchBudget,
        memory: &Budget,
    ) -> Result<BudgetVec<usize>, Error> {
        let mut output = BudgetVec::new(memory)?;
        let buckets = self
            .buckets
            .get(slot(target))
            .ok_or(Error::InvalidContext)?;
        append(&mut output, &buckets.universal, budget)?;
        if !buckets.tags.is_empty() {
            let tag = checked(element.tag_name(), budget)?;
            if tag.bytes().any(|byte| byte.is_ascii_uppercase()) {
                let mut folded = td_alloc::BudgetString::copy(memory, tag)?;
                folded.make_ascii_lowercase();
                lookup(&mut output, &buckets.tags, &folded, budget)?;
            } else {
                lookup(&mut output, &buckets.tags, tag, budget)?;
            }
        }
        if !buckets.ids.is_empty() {
            if let Some(id) = attribute(element, "id", budget)? {
                lookup(&mut output, &buckets.ids, id, budget)?;
            }
        }
        if !buckets.classes.is_empty() {
            if let Some(classes) = attribute(element, "class", budget)? {
                for class in classes.split(html_space).filter(|s| !s.is_empty()) {
                    lookup(&mut output, &buckets.classes, class, budget)?;
                }
            }
        }
        output.sort_unstable();
        output.dedup();
        Ok(output)
    }
}
fn lookup(
    output: &mut BudgetVec<usize>,
    map: &BudgetVec<(Text, usize)>,
    key: &str,
    budget: &mut MatchBudget,
) -> Result<(), Error> {
    budget.charge(1)?;
    let start = map.partition_point(|(name, _)| name.as_str() < key);
    let tail = map.get(start..).ok_or(Error::Limit("MAX_INDEX_ENTRIES"))?;
    let count = tail.partition_point(|(name, _)| name.as_str() == key);
    budget.charge(count)?;
    BudgetVec::try_reserve(output, count)?;
    for (_, rule) in tail.iter().take(count) {
        output.try_push(*rule)?;
    }
    Ok(())
}
fn append(
    output: &mut BudgetVec<usize>,
    bucket: &[usize],
    budget: &mut MatchBudget,
) -> Result<(), Error> {
    budget.charge(bucket.len())?;
    output.try_extend_from_slice(bucket)?;
    Ok(())
}
