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
    /// Scrollable padding box and current CSS offsets.
    pub scroll_width: f64,
    pub scroll_height: f64,
    pub scroll_left: f64,
    pub scroll_top: f64,
    /// Content box relative to the padding edge.
    pub content_x: f64,
    pub content_y: f64,
    pub content_width: f64,
    pub content_height: f64,
    pub viewport_width: f64,
    pub viewport_height: f64,
    /// Unrounded border edges clipped by ancestors in viewport
    /// coordinates. A missing box gives None. An inverted pair is
    /// empty unless the edges coincide at observer precision.
    pub visible: Option<[f64; 4]>,
}

/// Comparable only within this session, and only for a fixed set of
/// host inputs (including viewport, fonts, styles and scroll).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutVersion {
    epoch: u64,
    nodes: usize,
    records: usize,
    writes: u64,
    canvas: u64,
}

impl LayoutVersion {
    /// Given a clean snapshot of this session with unchanged host inputs,
    /// only public control writes occurred. Registering a new input or
    /// changing its markup also changes the tree version.
    pub fn only_controls_changed(self, clean: Self) -> bool {
        clean.records == 0
            && self.writes != clean.writes
            && self
                == Self {
                    writes: self.writes,
                    ..clean
                }
    }

    /// Compare to a clean snapshot in the same session with fixed host
    /// inputs. Canvas dimensions are DOM attributes, so changing them
    /// also changes the record count.
    pub fn only_canvas_changed(self, clean: Self) -> bool {
        clean.records == 0
            && self.canvas != clean.canvas
            && self
                == Self {
                    canvas: self.canvas,
                    ..clean
                }
    }
}

#[cfg(test)]
#[test]
fn paint_only_versions_require_a_clean_baseline_and_no_other_change() {
    let clean = LayoutVersion {
        epoch: 1,
        nodes: 2,
        records: 0,
        writes: 3,
        canvas: 4,
    };
    let edited = LayoutVersion { writes: 4, ..clean };
    assert!(edited.only_controls_changed(clean));
    assert!(!clean.only_controls_changed(clean));
    for other in [
        LayoutVersion { epoch: 2, ..edited },
        LayoutVersion { nodes: 3, ..edited },
        LayoutVersion {
            records: 1,
            ..edited
        },
        LayoutVersion {
            canvas: 5,
            ..edited
        },
    ] {
        assert!(!other.only_controls_changed(clean));
    }
    assert!(!LayoutVersion {
        records: 1,
        ..edited
    }
    .only_controls_changed(LayoutVersion {
        records: 1,
        ..clean
    }));
    let next = LayoutVersion { canvas: 5, ..clean };
    assert!(next.only_canvas_changed(clean));
    assert!(!clean.only_canvas_changed(clean));
    for other in [
        LayoutVersion { epoch: 2, ..next },
        LayoutVersion { nodes: 3, ..next },
        LayoutVersion { records: 1, ..next },
        LayoutVersion { writes: 4, ..next },
    ] {
        assert!(!other.only_canvas_changed(clean));
    }
    assert!(
        !LayoutVersion { records: 1, ..next }.only_canvas_changed(LayoutVersion {
            records: 1,
            ..clean
        })
    );
}

pub struct LayoutSource<'a>(pub(crate) &'a Dom);

impl<'a> LayoutSource<'a> {
    /// Whether the HTML projection could give this element a box.
    /// Charge each live parent link. Never use a prior snapshot here.
    pub fn may_project(&self, node: NodeId, call: &mut Binding<'_>) -> bool {
        self.projected(node, |n| call.charge(n))
    }

    fn projected(&self, node: NodeId, mut charge: impl FnMut(u32)) -> bool {
        let doc = self.0.tree.document();
        let Some(root) = td_dom::projection_root(doc, node, || charge(1)) else {
            return false;
        };
        root == doc.root() || self.0.hosted(root, &mut charge)
    }

    /// Whether only detached nodes or content excluded from the HTML
    /// projection changed. The previous boxes can be read, never published.
    pub fn same_boxes(&self, old: LayoutVersion, call: &mut Binding<'_>) -> bool {
        use td_html::document::{mutable::RecordKind, Namespace};
        let Some(current) = self.version() else {
            return false;
        };
        if old.epoch < self.0.layout_reset
            || old.epoch > current.epoch
            || current.writes != old.writes
            || current.canvas != old.canvas
            || current.records < old.records
        {
            return false;
        }
        let tree = &self.0.tree;
        const STEPS: usize = 1 << 14;
        let mut left = STEPS;
        for index in old.records..current.records {
            if left == 0 {
                return false;
            }
            call.charge(1);
            left -= 1;
            let Some(record) = tree.record(index) else {
                return false;
            };
            let Some(target) = tree.node(record.target) else {
                // Only parentless nodes could have been freed. A move
                // across the projection is recorded on its parent too.
                continue;
            };
            let id = if record.kind == RecordKind::CharacterData {
                let Some(parent) = target.parent() else {
                    continue;
                };
                parent
            } else {
                record.target
            };
            let mut spend = |n: u32| {
                call.charge(n);
                left = left.saturating_sub(n as usize);
            };
            let Some(e) = tree.node(id).and_then(|n| n.element()) else {
                if tree.node(id).is_some_and(|n| {
                    matches!(n.kind(), td_html::document::NodeKind::DocumentFragment)
                }) && !self.0.hosted(id, &mut spend)
                    && left > 0
                {
                    continue;
                }
                return false;
            };
            let projected = self.projected(id, spend);
            if left == 0 {
                return false;
            }
            if !projected {
                continue;
            }
            // An SVG root is a leaf to HTML, but :empty still sees
            // direct children. Require an element present across this
            // splice, and no change to the root's direct text.
            if record.kind != RecordKind::ChildList
                || e.namespace != Namespace::Svg
                || ![record.previous_sibling, record.next_sibling]
                    .into_iter()
                    .flatten()
                    .any(|s| tree.node(s).and_then(|n| n.element()).is_some())
            {
                return false;
            }
            for &changed in record.added.iter().chain(record.removed) {
                if left == 0 {
                    return false;
                }
                call.charge(1);
                left -= 1;
                if tree.node(changed).is_none_or(|n| n.text().is_some()) {
                    return false;
                }
            }
        }
        true
    }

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
            nodes: dom.tree.live_nodes(),
            records: dom.tree.record_count(),
            writes: dom.controls.writes,
            canvas: dom.canvases.as_ref().map_or(0, |c| c.version()),
        })
    }

    pub fn snapshot_over(
        &self,
        memory: &Budget,
        previous: Option<&Document>,
    ) -> Result<Document, MutationError> {
        self.0.project(memory, previous, true)
    }

    /// The page's judged base; none without a `base` element.
    pub fn base(&self) -> Result<Option<td_alloc::BudgetShared<td_url::Url>>, Termination> {
        Ok(self.0.base()?)
    }

    pub fn canvas(&self, node: NodeId) -> Option<crate::Canvas<'a>> {
        self.0.canvases.as_ref()?.read(self.0.tree.document(), node)
    }

    /// Intrinsic dimensions without looking up a bitmap.
    pub fn canvas_size(&self, node: NodeId) -> Option<(usize, usize)> {
        self.0.canvases.as_ref()?.size(self.0.tree.document(), node)
    }

    pub fn control(&self, node: NodeId) -> Option<Control<'a>> {
        self.0.controls.read(node)
    }

    pub fn edited_text(&self, node: NodeId) -> bool {
        self.0.controls.edited_text(node)
    }
}

/// Optional used dimensions in CSS pixels. Sides use TRBL order.
/// Size follows box-sizing. All supplied values must be finite
/// with magnitude at most u32::MAX.
pub struct ResolvedStyle<'a> {
    pub style: &'a td_css::ComputedStyle,
    pub size: Option<(f64, f64)>,
    pub padding: Option<[f64; 4]>,
    pub margin: Option<[f64; 4]>,
}

impl ResolvedStyle<'_> {
    pub(crate) fn length(&self, property: td_css::Property) -> Option<f64> {
        use td_css::Property::*;
        match property {
            Width => Some(self.size?.0),
            Height => Some(self.size?.1),
            PaddingTop => self.padding?.first().copied(),
            PaddingRight => self.padding?.get(1).copied(),
            PaddingBottom => self.padding?.get(2).copied(),
            PaddingLeft => self.padding?.last().copied(),
            MarginTop => self.margin?.first().copied(),
            MarginRight => self.margin?.get(1).copied(),
            MarginBottom => self.margin?.get(2).copied(),
            MarginLeft => self.margin?.last().copied(),
            _ => None,
        }
    }
}

pub trait PageHost: Host {
    /// Public focus and root viewport at the start of this task.
    fn window_state(&self) -> crate::WindowState {
        crate::WindowState::default()
    }

    /// An address a script tried to use exceeded the browser limit.
    fn long_address(&mut self, _length: crate::address::Length) {}

    /// Which script elements run.
    fn scripts(&mut self, _step: crate::script::Step) {}

    /// The reason a script element does not run, and its source where it
    /// has one that resolves.
    fn left_out(&mut self, _why: crate::script::LeftOut, _source: Option<&td_url::Url>) {}

    /// The same persistence policy applies to every session of a Storage.
    fn databases(&self) -> Option<&dyn crate::Databases> {
        None
    }

    /// User agent sent in HTTP requests.
    fn user_agent(&self) -> &'static str {
        ""
    }

    /// Fill the entire slice with secure system randomness or refuse.
    fn fill_random(&mut self, _bytes: &mut [u8]) -> bool {
        false
    }

    /// Publish a start before page code runs. Suspension leaves the
    /// same task active. Finish includes exceptions and termination.
    fn task_phase(&mut self, _phase: crate::TaskPhase) {}

    /// Stable opt-in for HTML canvas at realm creation.
    fn has_canvas(&self) -> bool {
        false
    }

    /// A stable decision made when the realm is created.
    fn has_computed_style(&self) -> bool {
        false
    }
    /// Lend the current style if retained. Charge scans to the binding
    /// and observe cancellation.
    fn computed_style(
        &mut self,
        _view: LayoutSource<'_>,
        _node: NodeId,
        _call: &mut Binding<'_>,
    ) -> Result<Option<ResolvedStyle<'_>>, Termination> {
        Ok(None)
    }

    /// A stable decision made when the realm is created.
    fn has_geometry(&self) -> bool {
        false
    }

    /// The same media inputs the stylesheet cascade sees this turn.
    /// Availability is fixed at realm creation.
    fn viewport(&self) -> Option<td_css::conditions::Environment> {
        None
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
    /// Opt in at realm creation for a live GET document.
    fn has_history(&self) -> bool {
        false
    }

    /// Initial fragment without '#', supplied only at realm creation.
    fn initial_fragment(&self) -> Option<&str> {
        None
    }
}
