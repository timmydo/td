//! Parser-inserted async scripts keep the original element as the
//! resource event target even after detachment or attribute changes.
use super::*;
use td_html::document::NodeId;

#[derive(Clone, Copy)]
pub(super) struct ElementTask {
    pub node: NodeId,
    added: bool,
    pub kind: Kind,
    pub inline: bool,
    pub access: Option<ScriptAccess>,
}

pub(super) struct Pending {
    pub element: ElementTask,
    pub input: BudgetString,
    pub integrity: Option<BudgetString>,
}

/// Owned by the DOM even while the import worker holds the graph.
/// The two stacks give insertion order without shifting queued sources.
pub(crate) struct AddedScripts {
    /// Until startup reports its own waiting count, all are pending.
    pub(crate) started: bool,
    fresh: BudgetVec<bool>,
    rules: BudgetShared<ScriptRules>,
    incoming: BudgetVec<Pending>,
    ready: BudgetVec<Pending>,
}

impl AddedScripts {
    pub(crate) fn new(b: &Budget, rules: BudgetShared<ScriptRules>) -> Result<Self, Termination> {
        Ok(Self {
            started: false,
            rules,
            fresh: BudgetVec::new(b)?,
            incoming: BudgetVec::new(b)?,
            ready: BudgetVec::new(b)?,
        })
    }

    pub(crate) fn created(&mut self, node: NodeId) -> Result<(), Termination> {
        while self.fresh.len() <= node.index() {
            self.fresh.try_push(false)?;
        }
        *self.fresh.get_mut(node.index()).ok_or(Fault::Corrupt)? = true;
        Ok(())
    }

    pub(crate) fn forget(&mut self, node: NodeId) -> bool {
        self.fresh
            .get_mut(node.index())
            .is_some_and(core::mem::take)
    }

    pub(crate) fn enqueue(
        &mut self,
        node: NodeId,
        kind: Kind,
        mode: crate::script::Mode,
        input: BudgetString,
        integrity: Option<&str>,
    ) -> Result<(), Termination> {
        let access = Some(self.rules.added(mode, integrity.is_some()));
        let integrity = integrity
            .map(|v| BudgetString::copy(input.budget(), v))
            .transpose()?;
        self.incoming.try_push(Pending {
            element: ElementTask {
                node,
                kind,
                access,
                inline: false,
                added: true,
            },
            input,
            integrity,
        })?;
        Ok(())
    }

    pub(crate) fn targets(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.incoming
            .iter()
            .chain(self.ready.iter())
            .map(|p| p.element.node)
    }

    pub(crate) fn len(&self) -> usize {
        self.incoming.len() + self.ready.len()
    }

    pub(super) fn take(&mut self) -> Option<Pending> {
        if self.ready.is_empty() {
            core::mem::swap(&mut self.incoming, &mut self.ready);
            self.ready.reverse();
        }
        self.ready.pop()
    }
}

impl Graph {
    pub(in crate::session) fn enqueue(
        &mut self,
        node: NodeId,
        kind: Kind,
        access: Option<ScriptAccess>,
        inline: bool,
        input: BudgetString,
        integrity: Option<BudgetString>,
    ) -> Result<(), Termination> {
        self.pending.try_push(Pending {
            element: ElementTask {
                added: false,
                node,
                kind,
                inline,
                access,
            },
            input,
            integrity,
        })?;
        Ok(())
    }

    pub(in crate::session) fn pending(&self) -> usize {
        self.pending.len()
    }

    pub(in crate::session) fn waiting(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(in crate::session) fn retain_targets(
        &self,
        out: &mut BudgetVec<NodeId>,
    ) -> Result<(), Termination> {
        for item in self.pending.iter().rev() {
            out.try_push(item.element.node)?;
        }
        Ok(())
    }
}

impl ImportRequest {
    pub(super) fn load_classic(
        &mut self,
        source: &mut dyn ModuleSource,
        reference: &str,
    ) -> Result<(), Termination> {
        if let Err(failure) = self.gather_classic(source, reference)? {
            self.graph.tell(source, &failure);
        }
        Ok(())
    }

    fn gather_classic(
        &mut self,
        source: &mut dyn ModuleSource,
        reference: &str,
    ) -> Result<Result<(), Failure>, Termination> {
        let integrity = self.integrity.as_deref();
        if integrity.is_some_and(|value| !source.readable(value)) {
            return Ok(Err(Failure::own(Loss::Left(LeftOut::Form))));
        }
        let graph = &mut self.graph;
        let budget = graph.document.budget().try_clone()?;
        let b = &budget;
        let mut url = BudgetString::new(b)?;
        if reference.len() > MAX_URL {
            return Ok(Err(Failure::own(Loss::Failed)));
        }
        if let Some(access) = self.element.and_then(|e| e.access) {
            if let Err(why) = source.begin_script(access) {
                return Ok(Err(Failure::own(why)));
            }
        }
        if let Err(why) = source.resolve(None, reference, true, &mut url) {
            if why == Loss::Memory {
                return Err(Termination::OutOfMemory);
            }
            return Ok(Err(Failure::of(why, url)));
        }
        if url.is_empty() || url.len() > MAX_URL {
            return Ok(Err(Failure::own(Loss::Failed)));
        }
        if !graph.allow_worker() {
            return Ok(Err(Failure::own(Loss::Many)));
        }
        check(source)?;
        let mut response = BudgetString::new(b)?;
        let mut body = BudgetString::new(b)?;
        let came = source.fetch_classic(&url, &mut response, &mut body);
        check(source)?;
        if let Err(why) = came {
            if why == Loss::Memory {
                return Err(Termination::OutOfMemory);
            }
            return Ok(Err(Failure::of(why, response)));
        }
        if response.is_empty() || response.len() > MAX_URL || body.len() > MAX_BYTES {
            return Ok(Err(Failure::own(Loss::Failed)));
        }
        if integrity
            .is_some_and(|value| !source.verifies(value, body.as_bytes(), &mut Digests::default()))
        {
            return Ok(Err(Failure::own(Loss::Failed)));
        }
        self.classic = Some((body, response));
        Ok(Ok(()))
    }
}

impl Session {
    pub(super) fn run_element(
        &mut self,
        host: &mut dyn crate::PageHost,
        request: &mut ImportRequest,
        element: ElementTask,
    ) -> Result<(), Termination> {
        let graph = &mut request.graph;
        let outcome = if let Some((body, response)) = request.classic.take() {
            let id = CLASSIC_BASE + graph.classics.len();
            graph.classics.try_push(response)?;
            self.page.dom.start_classic(host, element.node)?;
            Some(
                self.page
                    .step(host, Task::Script(decoded(&body), Some(id)), SLICE)?,
            )
        } else if let Some(id) = request.target {
            Some(
                self.page
                    .step(host, Task::Graph(graph, Some(id), false), SLICE)?,
            )
        } else {
            None
        };
        if let Some(out) = outcome {
            self.element(host, out)?;
        }
        self.page.dom.current_script = None;
        host.scripts(Step::Waiting(graph.pending() + self.page.dom.added_count()));
        if self.page.dom.pending_scripts.pop() != Some(element.node) {
            return Err(Fault::Corrupt.into());
        }
        if !element.inline || outcome.is_none() {
            let name = if outcome.is_some() { "load" } else { "error" };
            let out = self
                .page
                .step(host, Task::Dispatch(name, element.node), SLICE)?;
            self.dispatched(host, out)?;
        }
        if element.inline {
            graph.release_inline()?;
            self.page
                .engine
                .retain_modules(graph.len(), |id| graph.retained(id))?;
        }
        if !element.added && !graph.waiting() {
            self.page.dom.dynamic_import = graph.dynamic();
            self.complete_document(host)?;
        }
        Ok(())
    }
}
