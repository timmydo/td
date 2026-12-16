//! The content thread's inline script queue. Capture source before the
//! first task so DOM changes cannot add code to this queue.
use super::{
    dom,
    script::{classify, trim, Kind},
    Control, KeyEvent, Page, Task,
};
use td_alloc::{Budget, BudgetString, BudgetVec};
use td_html::{
    document::{parse_with_options, Document, Namespace, NodeId, ParseOptions},
    html5::{ParseError, ParseLimits},
};
use td_js::{EngineOptions, Fault, Host, Outcome, Termination};

pub(super) struct Prepared {
    doc: Document,
    limits: ParseLimits,
    sources: BudgetVec<BudgetString>,
}

pub struct Session {
    page: Page,
    exceptions: u32,
}

const SLICE: u64 = 50_000;

impl Session {
    /// The browser admits only eligible HTML replies without header CSP.
    /// None asks the caller to use the ordinary script-off parse.
    pub fn load(
        markup: &str,
        script: &Budget,
        options: EngineOptions,
        host: &mut dyn Host,
    ) -> Result<Option<Self>, Termination> {
        Self::prepare(markup, script, host)?
            .map(|page| Self::start(page, options, host, false, None))
            .transpose()
    }

    /// Explicitly grant a queue. Only a host enforcing the Fetch policy
    /// in td-js/DESIGN.md may translate its requests to network traffic.
    pub fn load_with_fetch(
        markup: &str,
        script: &Budget,
        options: EngineOptions,
        host: &mut dyn Host,
        queue: &Budget,
    ) -> Result<Option<Self>, Termination> {
        Self::prepare(markup, script, host)?
            .map(|page| Self::start(page, options, host, false, Some(queue)))
            .transpose()
    }

    /// Take one untrusted request. Resolve the reference against this
    /// page's URL, then apply policy to each hop before sending anything.
    pub fn take_fetch(&mut self) -> Option<super::FetchRequest> {
        self.page.dom.fetch.as_mut()?.take()
    }

    /// Run one completion task. An unknown, aborted or already answered
    /// ticket is ignored. The caller supplies only policy-filtered replies.
    pub fn deliver_reply(
        &mut self,
        host: &mut dyn Host,
        ticket: &super::FetchTicket,
        reply: super::FetchReply<'_>,
    ) -> Result<bool, Termination> {
        if let Some(t) = self.page.stopped {
            return Err(t);
        }
        let Some(args) = self
            .page
            .dom
            .fetch
            .as_mut()
            .and_then(|q| q.answer(ticket, reply))
        else {
            return Ok(false);
        };
        let out = self.page.step(host, Task::Reply(&args), SLICE)?;
        self.dispatched(host, out)?;
        Ok(true)
    }

    pub(super) fn prepare(
        markup: &str,
        script: &Budget,
        host: &mut dyn Host,
    ) -> Result<Option<Prepared>, Termination> {
        dom::check(host)?;
        let limits = ParseLimits::default();
        let (parsed, _) =
            parse_with_options(markup, limits, script, ParseOptions { scripting: true });
        let doc = match parsed {
            Ok(d) => d,
            Err(ParseError::Bytes | ParseError::Allocation) => {
                return Err(Termination::OutOfMemory)
            }
            Err(_) => return Ok(None),
        };
        let mut sources = BudgetVec::new(script)?;
        for (id, node) in dom::descendants(&doc, doc.root()) {
            dom::check(host)?;
            let Some(e) = node.element().filter(|e| e.namespace == Namespace::Html) else {
                continue;
            };
            if e.name.as_str() == "meta"
                && e.attribute("http-equiv")
                    .is_some_and(|s| trim(s).eq_ignore_ascii_case("content-security-policy"))
            {
                return Ok(None);
            }
            if !classify(e).is_some_and(|s| s.kind == Kind::Classic && s.src.is_none()) {
                continue;
            }
            let mut body = BudgetString::new(script)?;
            for (_, child) in doc.children(id) {
                if let Some(text) = child.text() {
                    body.try_push_str(text)?;
                }
            }
            if !body.is_empty() {
                sources.try_push(body)?;
            }
        }
        if sources.is_empty() {
            return Ok(None);
        }
        Ok(Some(Prepared {
            doc,
            limits,
            sources,
        }))
    }

    pub(super) fn start(
        page: Prepared,
        options: EngineOptions,
        host: &mut dyn Host,
        storage: bool,
        fetch: Option<&Budget>,
    ) -> Result<Self, Termination> {
        let Prepared {
            doc,
            limits,
            sources,
        } = page;
        let mut session = Session {
            page: Page::new_inner(doc, limits, options, host, storage, fetch)?,
            exceptions: 0,
        };
        for src in sources.iter() {
            let out = session
                .page
                .run_script(host, src.as_str().as_bytes(), SLICE)?;
            session.finish(host, out)?;
        }
        drop(sources);
        let page = &mut session.page;
        let root = page.document().root();
        let out = page.step(host, Task::Dispatch("DOMContentLoaded", root), SLICE)?;
        session.dispatched(host, out)?;
        Ok(session)
    }

    pub(super) fn stop(&mut self, reason: Termination) -> Termination {
        self.page.dom.fetch = None;
        *self.page.stopped.get_or_insert(reason)
    }

    fn finish(&mut self, host: &mut dyn Host, mut result: Outcome) -> Result<Outcome, Termination> {
        while result == Outcome::Suspended {
            result = self.page.resume(host, SLICE)?;
        }
        if result == Outcome::Threw {
            self.exceptions = self.exceptions.saturating_add(1);
        }
        Ok(result)
    }

    /// Returns whether the dispatch cancelled the default action.
    pub fn click(&mut self, host: &mut dyn Host, target: NodeId) -> Result<bool, Termination> {
        let out = self.page.click(host, target, SLICE)?;
        self.dispatched(host, out)
    }

    /// Current public edit state. HTML snapshots preserve default attributes.
    pub fn control(&self, target: NodeId) -> Option<Control<'_>> {
        self.page.control(target)
    }

    fn attached(&mut self, host: &mut dyn Host, target: NodeId) -> Result<bool, Termination> {
        if let Some(t) = self.page.stopped {
            return Err(t);
        }
        dom::check(host).map_err(|t| self.stop(t))?;
        Ok(self.page.dom.event_target(target) == target)
    }

    /// Dispatch an admitted public page key. True cancels the default action.
    pub fn keyboard(
        &mut self,
        host: &mut dyn Host,
        target: NodeId,
        key: KeyEvent<'_>,
    ) -> Result<bool, Termination> {
        if !self.attached(host, target)?
            || key.key.len() > 1024
            || key.code.len() > 1024
            || !self
                .page
                .dom
                .controls
                .accepts_key(self.page.document(), target)
        {
            return Ok(false);
        }
        let out = self.page.step(host, Task::Key(target, key), SLICE)?;
        self.dispatched(host, out)
    }

    /// Apply the full post-edit public value before firing input. The caller
    /// supplies inserted data separately and never forwards private edits.
    pub fn input(
        &mut self,
        host: &mut dyn Host,
        target: NodeId,
        value: Control<'_>,
        data: Option<&str>,
    ) -> Result<bool, Termination> {
        if !self.attached(host, target)? {
            return Ok(false);
        }
        let data = match value {
            Control::Text(_) => data,
            Control::Checkbox(_) => None,
        };
        if data.is_some_and(|s| s.len() > td_html::html5::MAX_ATTRIBUTE_BYTES) {
            return Ok(false);
        }
        let changed = self
            .page
            .dom
            .controls
            .write(target, value)
            .map_err(|t| self.stop(t))?;
        if !changed {
            return Ok(false);
        }
        let out = self.page.step(host, Task::Input(target, data), SLICE)?;
        self.dispatched(host, out)
    }

    /// Commit the current edit, after any input events for that control.
    pub fn change(&mut self, host: &mut dyn Host, target: NodeId) -> Result<bool, Termination> {
        if !self.attached(host, target)? || self.control(target).is_none() {
            return Ok(false);
        }
        let out = self
            .page
            .step(host, Task::Dispatch("change", target), SLICE)?;
        self.dispatched(host, out)
    }

    fn dispatched(&mut self, host: &mut dyn Host, out: Outcome) -> Result<bool, Termination> {
        if self.finish(host, out)? != Outcome::Normal {
            return Err(self.stop(Fault::Corrupt.into()));
        }
        Ok(self.page.default_prevented())
    }

    /// Earliest absolute deadline on the session's monotonic millisecond clock.
    pub fn next_timer_ms(&self) -> Option<u64> {
        if self.page.stopped.is_some() {
            None
        } else {
            self.page.dom.next_timer
        }
    }

    /// Run at most one due callback and drain its microtasks.
    pub fn run_due_timer(&mut self, host: &mut dyn Host) -> Result<bool, Termination> {
        if let Some(stop) = self.page.stopped {
            return Err(stop);
        }
        if self.next_timer_ms().is_none_or(|due| host.now() < due) {
            return Ok(false);
        }
        let out = self.page.step(host, Task::Timer, SLICE)?;
        self.dispatched(host, out)?;
        Ok(true)
    }

    pub fn errors(&self) -> u32 {
        self.exceptions.saturating_add(self.page.listener_errors())
    }

    pub fn dirty(&self) -> bool {
        self.page.dirty()
    }

    pub fn snapshot(&mut self, tree: &Budget) -> Result<Document, Termination> {
        self.page.snapshot(tree).map_err(dom::refusal)
    }
}
