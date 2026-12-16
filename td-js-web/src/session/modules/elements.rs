//! Parser-inserted async scripts keep the original element as the
//! resource event target even after detachment or attribute changes.
use super::*;
use td_html::document::NodeId;

#[derive(Clone, Copy)]
pub(super) struct ElementTask {
    node: NodeId,
    pub kind: Kind,
    pub inline: bool,
}

pub(super) struct Pending {
    pub element: ElementTask,
    pub input: BudgetString,
}

impl Graph {
    pub(in crate::session) fn enqueue(
        &mut self,
        node: NodeId,
        kind: Kind,
        inline: bool,
        input: BudgetString,
    ) -> Result<(), Termination> {
        if self.pending.len() >= MAX_EXTERNAL {
            return Err(Termination::OutOfMemory);
        }
        self.pending.try_push(Pending {
            element: ElementTask { node, kind, inline },
            input,
        })?;
        Ok(())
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
        let graph = &mut self.graph;
        let b = graph.document.budget();
        let mut url = BudgetString::new(b)?;
        if graph.classics.len() >= MAX_EXTERNAL
            || reference.len() > MAX_URL
            || !source.resolve(None, reference, true, &mut url)
            || url.is_empty()
            || url.len() > MAX_URL
        {
            return Ok(());
        }
        let attempts = graph.attempts.as_mut().ok_or(Fault::Corrupt)?;
        if *attempts == 0 {
            return Ok(());
        }
        check(source)?;
        *attempts -= 1;
        let mut response = BudgetString::new(b)?;
        let mut body = BudgetString::new(b)?;
        if source.fetch_classic(&url, &mut response, &mut body)
            && !response.is_empty()
            && response.len() <= MAX_URL
            && body.len() <= MAX_BYTES
        {
            self.classic = Some((body, response));
        }
        check(source)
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
            let id = MAX_UNITS + graph.classics.len();
            graph.classics.try_push(response)?;
            Some(
                self.page
                    .step(host, Task::Script(body.as_bytes(), Some(id)), SLICE)?,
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
            self.finish(host, out)?;
        }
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
            self.page.engine.retain_modules(|id| graph.retained(id))?;
        }
        if !graph.waiting() {
            // This request can have spent the final import slot.
            self.page.dom.dynamic_import = graph.dynamic();
            self.complete_document(host)?;
        }
        Ok(())
    }
}
