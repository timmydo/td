//! One appended stylesheet at a time. Only the render lane sees the
//! private continuation and decodes answers. The window holds a single
//! ticket and starts a normal sheet worker when a slot becomes available.
use super::*;
use td_charset::Encoding;
use td_html::document::NodeId;
use td_page::{
    gather::Scripted,
    tree::{Sheet, Tree},
};

pub enum Change {
    Keep,
    Cancel,
    Ask(Pending),
}

pub struct Collector {
    script: Option<Scripted>,
    initial: Option<Url>,
    may_start: bool,
    queued: td_alloc::BudgetVec<NodeId>,
    next: usize,
    active: Option<Active>,
}

struct Active {
    sheets: Sheets,
    node: NodeId,
    root: Option<usize>,
    shared: bool,
    before: gather::Tally,
}

impl Collector {
    pub fn new(
        script: Option<Scripted>,
        without_history: Option<&Url>,
        startup: &Tree,
        memory: &Budget,
    ) -> Option<Self> {
        let initial = match without_history.filter(|_| script.is_some()) {
            Some(url) => Some(crate::app::copy_url(memory, url)?),
            None => None,
        };
        Some(Self {
            script,
            initial,
            may_start: script.is_some() && !Sheets::needed(startup),
            queued: td_alloc::BudgetVec::new(memory).ok()?,
            next: 0,
            active: None,
        })
    }

    pub fn cancel(&mut self) -> Change {
        self.script = None;
        self.active = None;
        Change::Cancel
    }

    /// All earlier top-level sources must be unchanged. Skip embedded
    /// styles here: an edit cannot grant them new imports.
    pub fn appended(
        &mut self,
        old: &Tree,
        tree: &Tree,
        current: Option<&Sheets>,
        url: Option<&Url>,
        encoding: Encoding,
        memory: &Budget,
    ) -> Change {
        let (Some(script), Some(url)) = (self.script, url.or(self.initial.as_ref())) else {
            return Change::Keep;
        };
        if old.sheets().len() != tree.sheets().len() {
            let mut earlier = old.sheets().iter().peekable();
            for &node in tree.sheets() {
                if earlier.peek() == Some(&&node) {
                    earlier.next();
                } else if matches!(tree.sheet(node), Some(Sheet::Linked { .. })) {
                    // The preserved tree bounds this queue. Even a link
                    // beyond the fetch count needs an error event.
                    if self.queued.try_push(node).is_err() {
                        return self.cancel();
                    }
                }
            }
        }
        if self.active.is_some() || !url.https {
            return Change::Keep;
        }
        if let Some(&node) = self.queued.get(self.next) {
            self.next += 1;
            if self.next == self.queued.len() {
                self.queued.clear();
                self.next = 0;
            }
            let sheets = match current {
                Some(sheets) => sheets.continued(),
                None if self.may_start => {
                    self.may_start = false;
                    Sheets::for_script(old, url, encoding, memory, script)
                }
                None => return self.cancel(),
            };
            let Ok(mut sheets) = sheets else {
                return self.cancel();
            };
            let before = sheets.tally();
            let Ok(root) = sheets.append_link(tree, node, url) else {
                return self.cancel();
            };
            let integrity = tree
                .attribute(node, "integrity")
                .filter(|s| !s.trim_ascii().is_empty());
            let shared = integrity.is_some() || tree.attribute(node, "crossorigin").is_some();
            let active = Active {
                sheets,
                node,
                root,
                shared,
                before,
            };
            let pending = Pending::new(&active, integrity, None, memory);
            self.active = Some(active);
            return Change::Ask(pending);
        }
        Change::Keep
    }

    /// A nonterminal answer exposes neither a partial set of imports
    /// nor an event. At settlement install before dispatch so synchronous
    /// measurements in the handler see the new cascade.
    pub fn receive(
        &mut self,
        pending: &Pending,
        current: &mut Option<BudgetShared<Sheets>>,
        memory: &Budget,
    ) -> (Change, Option<(NodeId, bool)>) {
        let Some(mut active) = self.active.take() else {
            return (Change::Keep, None);
        };
        let sheets = &mut active.sheets;
        if let Some((at, _)) = sheets.wanted() {
            match pending.take() {
                Some(Answer::Came(arrived)) if arrived.at == at => {
                    if arrived.loaded.off_site {
                        sheets.foreign(at);
                    }
                    arrived.decode(sheets);
                }
                Some(Answer::Refused(index, why, _)) if index == at => sheets.refused(at, why),
                _ if pending.expired() => sheets.finish(),
                _ => sheets.refused(at, Refused::Skipped),
            }
        }
        if sheets.unsettled() && pending.expired() {
            sheets.finish();
        }
        if sheets.unsettled() {
            let next = Pending::new(&active, None, pending.deadline, memory);
            self.active = Some(active);
            return (Change::Ask(next), None);
        }
        let loaded = active.root.is_some_and(|at| sheets.answered(at).is_some())
            && active.before == sheets.tally();
        let Ok(next) = BudgetShared::new(memory, active.sheets) else {
            return (self.cancel(), Some((active.node, false)));
        };
        *current = Some(next);
        (Change::Keep, Some((active.node, loaded)))
    }
}

pub struct Pending {
    request: Option<Request>,
    deadline: Option<Instant>,
    mailbox: Option<BudgetShared<Mailbox>>,
}

struct Request {
    at: usize,
    url: BudgetString,
    foreign: bool,
    shared: bool,
    integrity: Option<BudgetString>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Pending {
    fn new(
        active: &Active,
        integrity: Option<&str>,
        deadline: Option<Instant>,
        memory: &Budget,
    ) -> Self {
        let request = active.sheets.wanted().and_then(|(at, url)| {
            if integrity.is_some_and(|s| !integrity::readable(s)) {
                return None;
            }
            Some(Request {
                at,
                url: BudgetString::copy(memory, url).ok()?,
                foreign: active.sheets.is_foreign(at),
                shared: active.shared,
                integrity: integrity
                    .map(|s| BudgetString::copy(memory, s))
                    .transpose()
                    .ok()?,
            })
        });
        Self {
            request,
            deadline,
            mailbox: None,
        }
    }

    pub fn cancel(&self) {
        if let Some(mailbox) = &self.mailbox {
            drop(Leaving(mailbox));
        }
    }

    fn expired(&self) -> bool {
        self.deadline.is_some_and(|end| Instant::now() >= end)
    }

    fn take(&self) -> Option<Answer> {
        let mut result = None;
        self.mailbox
            .as_ref()?
            .take(Duration::ZERO, |answer| result = Some(answer));
        result
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ready(
        &mut self,
        renderer: &Renderer,
        page: Option<&Url>,
        resources: Option<&BudgetShared<Resources>>,
        slots: &Slots,
        fetcher: &fetch::Shared,
        blocking: &Blocking,
        tally: Option<&Tally>,
        cookies: &cookies::Shared,
    ) -> bool {
        if let Some(mailbox) = &self.mailbox {
            return self.expired()
                || mailbox.gone.load(Ordering::SeqCst)
                || mailbox
                    .answers
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .any(Option::is_some);
        }
        let (Some(page), Some(resources), Some(tally)) =
            (page.filter(|p| p.https), resources, tally)
        else {
            return true;
        };
        if self.request.is_none() || self.expired() {
            return true;
        }
        let deadline = *self
            .deadline
            .get_or_insert_with(|| Instant::now() + STYLE_WAIT);
        let Some(slot) = slots.take() else {
            return false;
        };
        let Some(request) = self.request.take() else {
            return true;
        };
        let b = renderer.budget();
        let start = || {
            let mailbox = BudgetShared::new(
                b,
                Mailbox {
                    answers: Mutex::new(Default::default()),
                    ready: Condvar::new(),
                    gone: AtomicBool::new(false),
                },
            )?;
            let asked = Asked {
                at: request.at,
                url: request.url,
                grant: Some(Grant {
                    origin: BudgetString::copy(b, page.origin())?,
                    resources: resources.try_clone()?,
                    shared: request.shared,
                    local: !request.shared,
                    integrity: request.integrity,
                }),
                site: Site::of(page, b)?,
                foreign: request.foreign,
                page: blocking::page_text(page, b)?,
                blocking: blocking.try_clone()?,
                tally: tally.try_clone()?,
                cookies: cookies.try_clone()?,
                deadline,
                stopped: None,
                mailbox: mailbox.try_clone()?,
            };
            Ok::<_, BudgetError>((asked, mailbox))
        };
        let Ok((asked, mailbox)) = start() else {
            return true;
        };
        if spawn(fetcher, asked, slot).is_err() {
            return true;
        }
        self.mailbox = Some(mailbox);
        false
    }
}
