//! Visible, sibling-sorted projection of one immutable process snapshot.
use crate::budget::{Budget, Error as BudgetError, MemoryVec};
use crate::hierarchy::{ParentIssue, ProcessKey, DEPTH, ROWS};
use crate::snapshot::IdentityLock;
use crate::snapshot::{Names, Snapshot};
use core::cmp::Ordering;
use td_std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Key {
    Unavailable,
    Process(ProcessKey),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Column {
    Name,
    Pid,
    Uid,
    State,
    Cpu,
    CpuTime,
    Rss,
    TreeCpu,
    TreeRss,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Sort {
    pub column: Column,
    pub descending: bool,
}
impl Default for Sort {
    fn default() -> Self {
        Self {
            column: Column::Pid,
            descending: false,
        }
    }
}
impl Sort {
    pub fn flat(self) -> bool {
        matches!(
            self.column,
            Column::Cpu | Column::CpuTime | Column::Rss | Column::TreeCpu | Column::TreeRss
        )
    }
    pub fn click(&mut self, column: Column) {
        *self = Self {
            column,
            descending: if self.column == column {
                !self.descending
            } else {
                !matches!(column, Column::Name | Column::State)
            },
        };
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Row {
    pub key: Key,
    pub parent: Option<Key>,
    pub depth: u16,
    pub children: bool,
    pub expanded: bool,
    pub process: Option<usize>,
    pub context: bool,
    pub exception: bool,
}
impl Key {
    /// Format one visible row while the caller holds the identity table.
    pub fn cells(
        self,
        snapshot: &Snapshot<impl IdentityLock>,
        names: &Names<'_>,
        projected: Option<&Row>,
    ) -> ([crate::format::Text<32>; 8], crate::format::Text<4096>) {
        use crate::format::Text;
        use core::fmt::Write;
        let index = match self {
            Key::Unavailable => None,
            Key::Process(key) => snapshot
                .processes()
                .binary_search_by_key(&key, |p| p.key)
                .ok(),
        };
        let mut cells = [Text::<32>::default(); 8];
        if let Some(index) = index {
            if let Some(p) = snapshot.processes().get(index) {
                let node = snapshot.ancestry().get(index);
                cells = [
                    Text::number(Some(u64::from(p.key.pid))),
                    Text::number(p.uid.map(u64::from)),
                    Text::new(core::str::from_utf8(&[p.state]).unwrap_or("?")),
                    Text::percent(p.cpu, false),
                    Text::cpu_time(p.cpu_time_ms),
                    Text::bytes(p.rss, false),
                    Text::percent(
                        node.and_then(|n| n.cpu.value()),
                        node.is_some_and(|n| n.cpu.partial),
                    ),
                    Text::bytes(
                        node.and_then(|n| n.rss.value()),
                        node.is_some_and(|n| n.rss.partial),
                    ),
                ];
            }
        }
        let mut name = Text::<4096>::default();
        if projected.is_some_and(|r| r.exception) {
            let _ = name.write_str("[selected outside search] ");
        } else if projected.is_some_and(|r| r.context) {
            let _ = name.write_str("[context] ");
        }
        let text = match self {
            Key::Unavailable => "Parent unavailable",
            Key::Process(_) => index
                .and_then(|i| names.get(i))
                .map(|n| n.name())
                .unwrap_or("No longer observed"),
        };
        // Leave room for the explicit search label without splitting UTF-8.
        let bounded = Text::<4000>::truncated(text);
        let _ = name.write_str(bounded.as_str());

        (cells, name)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Budget(BudgetError),
    Invalid,
    Names,
}
impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Budget(e) => e.fmt(f),
            Self::Invalid => f.write_str("invalid process projection"),
            Self::Names => f.write_str("process names unavailable"),
        }
    }
}
impl core::error::Error for Error {}
impl From<BudgetError> for Error {
    fn from(e: BudgetError) -> Self {
        Self::Budget(e)
    }
}
fn push<T>(v: &mut MemoryVec<T>, value: T) -> Result<(), Error> {
    v.push(value).map_err(|_| Error::Invalid)
}
fn filled<T: Copy>(budget: &Arc<Budget>, count: usize, value: T) -> Result<MemoryVec<T>, Error> {
    let mut result = MemoryVec::new(budget, count)?;
    for _ in 0..count {
        push(&mut result, value)?;
    }
    Ok(result)
}
/// The expanded default stores only explicit collapses, bounded by the roster.
#[derive(Debug)]
pub struct Expansion {
    collapsed: MemoryVec<Key>,
}
impl Expansion {
    pub fn new(budget: &Arc<Budget>) -> Result<Self, Error> {
        Ok(Self {
            collapsed: MemoryVec::new(budget, 64)?,
        })
    }
    pub fn clear(&mut self) {
        self.collapsed.clear();
    }
    pub fn expanded(&self, key: Key) -> bool {
        self.collapsed.binary_search(&key).is_err()
    }
    pub fn set(&mut self, key: Key, expanded: bool) -> Result<(), Error> {
        match (self.collapsed.binary_search(&key), expanded) {
            (Ok(index), true) => {
                self.collapsed.remove(index);
            }
            (Err(_), false) => {
                if self.collapsed.len() > ROWS {
                    return Err(Error::Invalid);
                }
                if self.collapsed.len() == self.collapsed.capacity() {
                    self.collapsed
                        .reserve((self.collapsed.len() * 2).min(ROWS + 1))?;
                }
                push(&mut self.collapsed, key)?;
                self.collapsed.sort_unstable();
            }
            _ => {}
        }
        Ok(())
    }
    pub fn retain_snapshot(&mut self, snapshot: &Snapshot<impl IdentityLock>) {
        self.collapsed.retain(|key| match key {
            Key::Unavailable => true,
            Key::Process(key) => snapshot
                .processes()
                .binary_search_by_key(key, |p| p.key)
                .is_ok(),
        });
    }
    pub fn reveal(&mut self, snapshot: &Snapshot<impl IdentityLock>, key: ProcessKey) {
        let Ok(mut index) = snapshot.processes().binary_search_by_key(&key, |p| p.key) else {
            return;
        };
        for _ in 0..=DEPTH {
            let Some(node) = snapshot.ancestry().get(index) else {
                break;
            };
            if let Some(parent) = node.parent {
                if let Some(process) = snapshot.processes().get(parent) {
                    let _ = self.set(Key::Process(process.key), true);
                }
                index = parent;
            } else {
                if node.issue != ParentIssue::None {
                    let _ = self.set(Key::Unavailable, true);
                }
                break;
            }
        }
    }
}
#[derive(Debug)]
pub struct Projection {
    rows: MemoryVec<Row>,
}
fn compare(
    snapshot: &Snapshot<impl IdentityLock>,
    names: &Names<'_>,
    a: usize,
    b: usize,
    sort: Sort,
) -> Ordering {
    let Some((a_row, b_row)) = snapshot.processes().get(a).zip(snapshot.processes().get(b)) else {
        return a.cmp(&b);
    };
    let order = match sort.column {
        Column::Name => names
            .get(a)
            .map(|n| n.name())
            .cmp(&names.get(b).map(|n| n.name())),
        Column::Pid => a_row.key.pid.cmp(&b_row.key.pid),
        Column::Uid => a_row.uid.cmp(&b_row.uid),
        Column::State => a_row.state.cmp(&b_row.state),
        Column::Cpu => a_row.cpu.cmp(&b_row.cpu),
        Column::CpuTime => a_row.cpu_time_ms.cmp(&b_row.cpu_time_ms),
        Column::Rss => a_row.rss.cmp(&b_row.rss),
        Column::TreeCpu => snapshot
            .ancestry()
            .get(a)
            .and_then(|n| n.cpu.value())
            .cmp(&snapshot.ancestry().get(b).and_then(|n| n.cpu.value())),
        Column::TreeRss => snapshot
            .ancestry()
            .get(a)
            .and_then(|n| n.rss.value())
            .cmp(&snapshot.ancestry().get(b).and_then(|n| n.rss.value())),
    };
    (if sort.descending {
        order.reverse()
    } else {
        order
    })
    .then_with(|| a_row.key.cmp(&b_row.key))
}
fn decimal_contains(mut number: u32, query: &str) -> bool {
    let mut bytes = [0; 10];
    let mut start = bytes.len();
    loop {
        start = start.saturating_sub(1);
        if let Some(slot) = bytes.get_mut(start) {
            *slot = b'0' + (number % 10) as u8;
        }
        number /= 10;
        if number == 0 {
            break;
        }
    }
    bytes
        .get(start..)
        .and_then(|b| core::str::from_utf8(b).ok())
        .is_some_and(|text| text.contains(query))
}
fn matches_query(
    snapshot: &Snapshot<impl IdentityLock>,
    names: &Names<'_>,
    index: usize,
    query: &str,
) -> bool {
    query.is_empty()
        || names
            .get(index)
            .is_some_and(|name| name.name().contains(query))
        || snapshot.processes().get(index).is_some_and(|p| {
            decimal_contains(p.key.pid, query)
                || p.uid.is_some_and(|uid| decimal_contains(uid, query))
        })
}
fn parent(
    snapshot: &Snapshot<impl IdentityLock>,
    index: usize,
    root: Option<usize>,
) -> Option<usize> {
    if root == Some(index) {
        return None;
    }
    let node = snapshot.ancestry().get(index)?;
    node.parent
        .or_else(|| (node.issue != ParentIssue::None).then_some(snapshot.processes().len()))
}
fn key(snapshot: &Snapshot<impl IdentityLock>, index: usize) -> Option<Key> {
    if index == snapshot.processes().len() {
        Some(Key::Unavailable)
    } else {
        snapshot.processes().get(index).map(|p| Key::Process(p.key))
    }
}
impl Projection {
    pub fn new(
        budget: &Arc<Budget>,
        snapshot: &Snapshot<impl IdentityLock>,
        sort: Sort,
        query: &str,
        selected: Option<ProcessKey>,
        expansion: &Expansion,
    ) -> Result<Self, Error> {
        Self::for_root(budget, snapshot, sort, query, selected, expansion, None)
    }
    pub fn for_root(
        budget: &Arc<Budget>,
        snapshot: &Snapshot<impl IdentityLock>,
        sort: Sort,
        query: &str,
        selected: Option<ProcessKey>,
        expansion: &Expansion,
        root: Option<ProcessKey>,
    ) -> Result<Self, Error> {
        if query.len() > 256 {
            return Err(Error::Invalid);
        }
        snapshot
            .with_identities(|names| {
                Self::build(
                    budget, snapshot, sort, query, selected, expansion, root, &names,
                )
            })
            .map_err(|_| Error::Names)?
    }
    #[allow(clippy::too_many_arguments)]
    fn build(
        budget: &Arc<Budget>,
        snapshot: &Snapshot<impl IdentityLock>,
        sort: Sort,
        query: &str,
        selected: Option<ProcessKey>,
        expansion: &Expansion,
        root: Option<ProcessKey>,
        names: &Names<'_>,
    ) -> Result<Self, Error> {
        let root_index = root.and_then(|key| {
            snapshot
                .processes()
                .binary_search_by_key(&key, |p| p.key)
                .ok()
        });
        if root.is_some() && root_index.is_none() {
            return Ok(Self {
                rows: MemoryVec::new(budget, 0)?,
            });
        }
        let count = snapshot.processes().len();
        let mut order = MemoryVec::new(budget, count + 1)?;
        if sort.flat() && root.is_none() {
            let mut rows = MemoryVec::new(budget, count)?;
            for (index, process) in snapshot.processes().iter().enumerate() {
                let matching = matches_query(snapshot, names, index, query);
                if matching || selected == Some(process.key) {
                    push(&mut order, index)?;
                }
            }
            order.sort_unstable_by(|a, b| compare(snapshot, names, *a, *b, sort));
            for index in order.iter().copied() {
                push(
                    &mut rows,
                    Row {
                        key: key(snapshot, index).ok_or(Error::Invalid)?,
                        parent: None,
                        depth: 0,
                        children: false,
                        expanded: false,
                        process: Some(index),
                        context: false,
                        exception: snapshot
                            .processes()
                            .get(index)
                            .is_some_and(|p| selected == Some(p.key))
                            && !matches_query(snapshot, names, index, query),
                    },
                )?;
            }
            return Ok(Self { rows });
        }
        let mut synthetic = false;
        let mut matches = filled(budget, count + 1, false)?;
        let mut kept = filled(budget, count + 1, false)?;
        let mut exceptions = filled(budget, count + 1, false)?;
        for (index, process) in snapshot.processes().iter().enumerate() {
            if let Some(root) = root_index {
                let mut ancestor = Some(index);
                let mut included = false;
                for _ in 0..=DEPTH {
                    let Some(at) = ancestor else { break };
                    if at == root {
                        included = true;
                        break;
                    }
                    ancestor = snapshot.ancestry().get(at).and_then(|node| node.parent);
                }
                if !included {
                    continue;
                }
            }
            push(&mut order, index)?;
            synthetic |= parent(snapshot, index, root_index) == Some(count);
            let matching = matches_query(snapshot, names, index, query);
            *matches.get_mut(index).ok_or(Error::Invalid)? = matching;
            let exception = selected == Some(process.key) && !matching;
            if matching || exception {
                let mut ancestor = Some(index);
                for _ in 0..=DEPTH {
                    let Some(at) = ancestor else { break };
                    *kept.get_mut(at).ok_or(Error::Invalid)? = true;
                    if exception && at == index {
                        *exceptions.get_mut(at).ok_or(Error::Invalid)? = true;
                    }
                    ancestor = parent(snapshot, at, root_index);
                }
            }
        }
        if synthetic {
            push(&mut order, count)?;
        }
        order.sort_unstable_by(|a, b| {
            parent(snapshot, *a, root_index)
                .cmp(&parent(snapshot, *b, root_index))
                .then_with(|| {
                    if *a == count || *b == count {
                        a.cmp(b)
                    } else {
                        compare(snapshot, names, *a, *b, sort)
                    }
                })
        });
        let mut first = filled(budget, count + 2, None)?;
        let mut next = filled(budget, count + 1, None)?;
        let root = count + 1;
        for index in order.iter().rev().copied() {
            if !kept.get(index).copied().unwrap_or(false) {
                continue;
            }
            let group = parent(snapshot, index, root_index).unwrap_or(root);
            let head = first.get_mut(group).ok_or(Error::Invalid)?;
            *next.get_mut(index).ok_or(Error::Invalid)? = *head;
            *head = Some(index);
        }
        let mut rows = MemoryVec::new(budget, count + usize::from(synthetic))?;
        let mut stack = MemoryVec::new(budget, DEPTH + 2)?;
        let mut current = first.get(root).copied().flatten();
        let mut depth = 0u16;
        while let Some(index) = current {
            let id = key(snapshot, index).ok_or(Error::Invalid)?;
            let child = first.get(index).copied().flatten();
            let expanded = expansion.expanded(id) || (!query.is_empty() && child.is_some());
            push(
                &mut rows,
                Row {
                    key: id,
                    parent: parent(snapshot, index, root_index).and_then(|p| key(snapshot, p)),
                    depth,
                    children: child.is_some(),
                    expanded,
                    process: (index < count).then_some(index),
                    context: !query.is_empty() && !matches.get(index).copied().unwrap_or(false),
                    exception: exceptions.get(index).copied().unwrap_or(false),
                },
            )?;
            let sibling = next.get(index).copied().flatten();
            if expanded && child.is_some() {
                push(&mut stack, sibling)?;
                depth = depth
                    .checked_add(1)
                    .filter(|d| usize::from(*d) <= DEPTH)
                    .ok_or(Error::Invalid)?;
                current = child;
            } else {
                current = sibling;
                while current.is_none() {
                    let Some(sibling) = stack.pop() else { break };
                    depth = depth.saturating_sub(1);
                    current = sibling;
                }
            }
        }
        Ok(Self { rows })
    }
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }
}
