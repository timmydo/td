//! The embedder publishes one public window snapshot and decides whether
//! to act on requests after the DOM task completes.
use super::{check, Dom};
use crate::PageHost;
use td_html::document::NodeId;
use td_js::{Binding, BindingError, Reply, StrView, Termination};

#[derive(Clone, Copy, Debug, Default)]
pub struct WindowState {
    pub active: Option<NodeId>,
    /// Root viewport origin in CSS pixels.
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusRequest {
    /// The second argument is preventScroll.
    Focus(NodeId, bool),
    Blur(NodeId),
}

/// The last absolute assignment and any subsequent relative movements
/// on one axis, or a displacement from the displayed offset.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScrollAxis {
    To(f64),
    By(f64),
}

impl ScrollAxis {
    fn update(self, amount: Option<f64>, absolute: bool) -> Self {
        let Some(n) = amount else { return self };
        if absolute {
            return Self::To(n);
        }
        let add = |old: f64| (old + n).clamp(f64::MIN, f64::MAX);
        match self {
            Self::To(old) => Self::To(add(old)),
            Self::By(old) => Self::By(add(old)),
        }
    }

    pub fn delta(self, current: f64) -> f64 {
        match self {
            Self::To(n) => n - current,
            Self::By(n) => n,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScrollRequest {
    /// Preserve the current position for an omitted axis.
    To(Option<f64>, Option<f64>),
    By(f64, f64),
    /// The second argument selects top instead of bottom alignment.
    IntoView(NodeId, bool),
    Element(NodeId, ScrollAxis, ScrollAxis),
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WindowRequests {
    pub focus: Option<FocusRequest>,
    pub scroll: Option<ScrollRequest>,
}

fn finite(value: f64) -> f64 {
    if value.is_finite() {
        value
    } else {
        0.
    }
}

impl Dom {
    pub(super) fn attached_element(
        &self,
        host: &mut dyn PageHost,
        call: &mut Binding<'_>,
        id: NodeId,
    ) -> Result<bool, Termination> {
        if self.tree.node(id).and_then(|n| n.element()).is_none() {
            return Ok(false);
        }
        let mut at = id;
        while at != self.tree.root() {
            call.charge(1);
            check(host)?;
            let Some(parent) = self.composed_parent(at) else {
                return Ok(false);
            };
            at = parent;
        }
        Ok(true)
    }

    pub(super) fn window_call(
        &mut self,
        host: &mut dyn PageHost,
        call: &mut Binding<'_>,
    ) -> Result<Reply<'static>, BindingError> {
        let op = call.text(1)?;
        let is = |name: &[u8]| op.same(StrView::Latin1(name));
        if is(b"active") {
            if let Some(id) = host.window_state().active {
                if self.controls.accepts_key(self.tree.document(), id)
                    && self.attached_element(host, call, id)?
                {
                    return Ok(Reply::Number(id.index() as f64));
                }
            }
            return Ok(Reply::Null);
        }
        if is(b"x") || is(b"y") {
            let state = host.window_state();
            return Ok(Reply::Number(finite(if is(b"x") {
                state.x
            } else {
                state.y
            })));
        }
        let element = is(b"boxTo") || is(b"boxBy");
        if element && !host.has_geometry() {
            return Err(BindingError::Type("Geometry unavailable"));
        }
        let absolute = is(b"to") || is(b"boxTo");
        if absolute || is(b"by") || element {
            let x = finite(call.number(2)?);
            let y = finite(call.number(3)?);
            let mask = call.number(4)?;
            let x = matches!(mask, 1.0 | 3.0).then_some(x);
            let y = matches!(mask, 2.0 | 3.0).then_some(y);
            if x.is_some() || y.is_some() {
                self.window.scroll = Some(if element {
                    let id = self.resolve(call.number(5)?)?;
                    if !self.attached_element(host, call, id)?
                        || !self.controls.accepts_key(self.tree.document(), id)
                    {
                        return Ok(Reply::Undefined);
                    }
                    let (left, top) = match self.window.scroll {
                        Some(ScrollRequest::Element(old, left, top)) if old == id => (left, top),
                        _ => (ScrollAxis::By(0.), ScrollAxis::By(0.)),
                    };
                    ScrollRequest::Element(id, left.update(x, absolute), top.update(y, absolute))
                } else if absolute {
                    ScrollRequest::To(x, y)
                } else {
                    ScrollRequest::By(x.unwrap_or_default(), y.unwrap_or_default())
                });
            }
            return Ok(Reply::Undefined);
        }
        let into = is(b"into");
        let focus = is(b"focus");
        if !into && !focus && !is(b"blur") {
            return Err(BindingError::Type("Invalid window request"));
        }
        let id = self.resolve(call.number(2)?)?;
        if self.attached_element(host, call, id)? {
            if into {
                self.window.scroll = Some(ScrollRequest::IntoView(id, call.number(3)? == 1.0));
            } else if self.controls.accepts_key(self.tree.document(), id) {
                let link = self
                    .tree
                    .node(id)
                    .and_then(|n| n.element())
                    .is_some_and(|e| {
                        if !matches!(e.name.as_str(), "a" | "area") {
                            return false;
                        }
                        call.charge(e.attributes.len() as u32);
                        e.attribute("href").is_some()
                    });
                if focus {
                    if link || self.controls.read(id).is_some() {
                        self.window.focus = Some(FocusRequest::Focus(id, call.number(3)? == 1.0));
                    }
                } else {
                    let active = match self.window.focus {
                        Some(FocusRequest::Focus(pending, _)) => Some(pending),
                        _ => host.window_state().active,
                    };
                    if active == Some(id) {
                        self.window.focus = Some(FocusRequest::Blur(id));
                    }
                }
            }
        }
        Ok(Reply::Undefined)
    }
}
