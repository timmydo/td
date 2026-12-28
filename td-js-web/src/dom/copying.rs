//! Same-document copies use the fragment admission policy. The
//! browser keeps private input, focus, files and listeners by identity.
use super::*;
use td_html::document::mutable::CopyMode;

fn copy_error(error: MutationError) -> BindingError {
    match error {
        MutationError::Kind => BindingError::Type("Unsupported node copy"),
        MutationError::Nodes => BindingError::Range("Copy exceeds the document node limit"),
        MutationError::Attributes | MutationError::AttributesPerTag => {
            BindingError::Range("Copy exceeds the document attribute limit")
        }
        MutationError::Bytes => BindingError::Range("Copy exceeds the document byte limit"),
        MutationError::Work => BindingError::Range("Copy exceeds the work limit"),
        _ => edit(error),
    }
}

impl Dom {
    pub(super) fn copy_node(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
        source: NodeId,
        deep: bool,
    ) -> Result<Reply<'static>, BindingError> {
        let mut fuel = Fuel::new(MAX_WORK);
        let mut stopped = None;
        let controls = &self.controls;
        let pairs = self.tree.copy_subtree(source, deep, &mut fuel, |id, node| {
            if let Err(error) = check(host) {
                stopped = Some(error);
                return CopyMode::Refuse;
            }
            let Some(e) = node.element() else {
                return CopyMode::Keep;
            };
            if !markup::allowed(e) {
                return CopyMode::Refuse;
            }
            if e.namespace == Namespace::Html
                && (e.name == "textarea" || (e.name == "input" && controls.read(id).is_none()))
            {
                return CopyMode::Clear;
            }
            CopyMode::Keep
        });
        call.charge((MAX_WORK - fuel.left()) as u32);
        if let Some(error) = stopped {
            return Err(error.into());
        }
        let pairs = pairs.map_err(copy_error)?;
        let root = pairs.first().ok_or(Termination::Fault(Fault::Corrupt))?.1;
        let extra = self.tree.document().len().saturating_sub(self.ids.len());
        BudgetVec::try_reserve(&mut self.ids, extra).map_err(Termination::from)?;
        self.controls.copy_fields(&pairs, host, call)?;
        for &(_, id) in &pairs {
            check(host)?;
            call.charge(1);
            if self.tree.node(id).and_then(|n| n.element()).is_some() {
                self.lookups.identified(&self.tree, id, call);
                self.expose(id)?;
            }
        }
        self.expose(root)
    }
}
