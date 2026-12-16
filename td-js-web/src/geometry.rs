//! Layout reads stay on the caller's thread. The host cannot re-enter
//! the engine or consume pending publication records through this view.
use super::{dom::Dom, Control};
use td_alloc::Budget;
use td_html::document::{mutable::MutationError, Document, NodeId};
use td_js::{Binding, Host, Termination};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Geometry {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub client_width: f64,
    pub client_height: f64,
}

/// Comparable only within this session, and only for a fixed set of
/// host inputs (including viewport, fonts, styles and scroll).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutVersion {
    epoch: u64,
    records: usize,
    writes: u64,
}

pub struct LayoutSource<'a>(pub(crate) &'a Dom);

impl<'a> LayoutSource<'a> {
    /// None forbids reuse, including when the previous read gave None.
    pub fn version(&self) -> Option<LayoutVersion> {
        let dom = self.0;
        if dom.tree.dropped_records() != 0
            || dom.epoch == u64::MAX
            || dom.controls.writes == u64::MAX
        {
            return None;
        }
        Some(LayoutVersion {
            epoch: dom.epoch,
            records: dom.tree.record_count(),
            writes: dom.controls.writes,
        })
    }

    pub fn snapshot_over(
        &self,
        memory: &Budget,
        previous: Option<&Document>,
    ) -> Result<Document, MutationError> {
        self.0.tree.snapshot_over(memory, previous)
    }

    pub fn control(&self, node: NodeId) -> Option<Control<'a>> {
        self.0.controls.read(node)
    }
}

pub trait PageHost: Host {
    /// A stable decision made when the realm is created.
    fn has_geometry(&self) -> bool {
        false
    }

    /// Return the current viewport-relative border box and client sizes
    /// in CSS pixels. Charge scans to the binding and observe cancellation.
    fn geometry(
        &mut self,
        _view: LayoutSource<'_>,
        _node: NodeId,
        _call: &mut Binding<'_>,
    ) -> Result<Geometry, Termination> {
        Err(Termination::Fault(td_js::Fault::Corrupt))
    }
}
