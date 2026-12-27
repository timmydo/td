//! One live document's entries. The host alone navigates away.
use super::{
    dom::{bounded_string, check},
    HistoryState, PageHost,
};
use td_alloc::{BudgetString, BudgetVec};
use td_js::{Binding, BindingError, Fault, Reply, StrView, Termination};
use td_url::{Url, MAX_URL};

const LIMIT: usize = 64;
const BAD: Termination = Termination::Fault(Fault::Corrupt);
struct Entry {
    url: BudgetString,
    number: u64,
    fragment: bool,
}

pub(super) enum Motion {
    Traverse(i32),
    Fragment(BudgetString),
}

pub(super) struct History {
    entries: BudgetVec<Entry>,
    index: usize,
    revision: u64,
    pushes: u64,
    pending: BudgetVec<Motion>,
}

pub(super) fn without_hash(url: &str) -> &str {
    url.split_once('#').map_or(url, |(base, _)| base)
}

fn same_origin(old: &str, new: &str) -> bool {
    let new = without_hash(new);
    super::url::document_address(new)
        && Url::parse(without_hash(old)).is_ok_and(|url| {
            new.strip_prefix(url.origin())
                .is_some_and(|tail| tail.starts_with('/'))
        })
}

fn target(
    host: &mut dyn PageHost,
    old: &BudgetString,
    fragment: &str,
) -> Result<Option<BudgetString>, Termination> {
    let base = without_hash(old);
    if fragment.len() > MAX_URL {
        return Ok(None);
    }
    let mut url = BudgetString::copy(old.budget(), base)?;
    url.try_push('#')?;
    super::url::escape(host, &mut url, fragment, super::url::Part::Fragment)?;
    Ok((url.len() <= MAX_URL).then_some(url))
}

impl History {
    pub fn new(host: &mut dyn PageHost, address: &BudgetString) -> Result<Self, Termination> {
        let b = address.budget();
        let mut entries = td_alloc::BudgetVec::with_capacity(b, LIMIT)?;
        let mut url = BudgetString::copy(b, address)?;
        if let Some(fragment) = host.initial_fragment().filter(|s| s.len() <= MAX_URL) {
            let fragment = BudgetString::copy(b, fragment)?;
            if let Some(initial) = target(host, address, &fragment)? {
                url = initial;
            }
        }
        entries.try_push(Entry {
            url,
            number: 0,
            fragment: false,
        })?;
        Ok(Self {
            entries,
            index: 0,
            revision: 0,
            pushes: 0,
            pending: BudgetVec::new(b)?,
        })
    }

    pub fn state(&self) -> Option<HistoryState<'_>> {
        let entry = self.entries.get(self.index)?;
        Some(HistoryState {
            url: &entry.url,
            revision: self.revision,
            entry: entry.number,
            pushes: self.pushes,
            back: self.index,
            forward: self.entries.len() - self.index - 1,
            fragment_entry: entry.fragment,
        })
    }

    pub fn due(&self) -> bool {
        !self.pending.is_empty()
    }
    pub fn take(&mut self) -> Option<Motion> {
        self.pending.remove(0)
    }
    fn current(&self) -> Result<&BudgetString, Termination> {
        Ok(&self.entries.get(self.index).ok_or(BAD)?.url)
    }
    fn write(&mut self, url: BudgetString, push: bool, fragment: bool) -> Result<(), Termination> {
        if push {
            self.entries.truncate(self.index + 1);
            if self.entries.len() == LIMIT {
                self.entries.remove(0);
            }
            self.pushes = self.pushes.checked_add(1).ok_or(BAD)?;
            self.index = self.entries.len();
            self.entries.try_push(Entry {
                url,
                number: self.pushes,
                fragment,
            })?;
        } else {
            let entry = self.entries.get_mut(self.index).ok_or(BAD)?;
            entry.url = url;
            entry.fragment = false;
        }
        self.revision = self.revision.checked_add(1).ok_or(BAD)?;
        Ok(())
    }

    pub fn traverse(&mut self, delta: i32) -> Result<Option<BudgetString>, Termination> {
        let Some(next) = self
            .index
            .checked_add_signed(delta as isize)
            .filter(|&n| n != self.index && n < self.entries.len())
        else {
            return Ok(None);
        };
        let current = self.current()?;
        let previous = BudgetString::copy(current.budget(), current)?;
        self.index = next;
        self.revision = self.revision.checked_add(1).ok_or(BAD)?;
        Ok(Some(previous))
    }
    pub fn fragment(
        &mut self,
        host: &mut dyn PageHost,
        fragment: &str,
    ) -> Result<Option<BudgetString>, Termination> {
        let current = self.current()?;
        let Some(url) = target(host, current, fragment)? else {
            return Ok(None);
        };
        if current.as_str() == url.as_str() {
            return Ok(None);
        }
        let previous = BudgetString::copy(current.budget(), current)?;
        self.write(url, true, true)?;
        Ok(Some(previous))
    }

    pub fn call(
        &mut self,
        host: &mut dyn PageHost,
        call: &mut Binding<'_>,
    ) -> Result<Reply<'static>, BindingError> {
        check(host)?;
        let op = call.text(1)?;
        let is = |opname: &[u8]| op.same(StrView::Latin1(opname));
        if is(b"index") {
            return Ok(Reply::Number(self.index as f64));
        }
        if is(b"length") {
            return Ok(Reply::Number(self.entries.len() as f64));
        }
        let go = is(b"go");
        let hash = is(b"fragment");
        let push = is(b"push");
        let replace = is(b"replace");
        let queue = |pending: &mut BudgetVec<Motion>, motion| {
            if pending.len() >= LIMIT {
                return Err(BindingError::Range("Too many history requests"));
            }
            pending.try_push(motion).map_err(Termination::from)?;
            Ok(())
        };
        if go {
            let delta = call.number(2)? as i32;
            if delta != 0 {
                queue(&mut self.pending, Motion::Traverse(delta))?;
            }
            return Ok(Reply::Undefined);
        }
        let mut url = BudgetString::new(self.entries.budget()).map_err(Termination::from)?;
        if !bounded_string(host, &mut url, call.text(2)?, MAX_URL)? {
            return Ok(Reply::Bool(false));
        }
        call.charge(url.len() as u32);
        if hash {
            queue(&mut self.pending, Motion::Fragment(url))?;
            return Ok(Reply::Undefined);
        }
        if !push && !replace {
            return Err(BAD.into());
        }
        if !same_origin(self.current()?, &url) {
            return Ok(Reply::Bool(false));
        }
        self.write(url, push, false)?;
        Ok(Reply::Bool(true))
    }
}
