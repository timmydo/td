//! Listener hints and browser-supplied UI event fields.
use td_html::document::NodeId;
use td_js::{Argument, Fault, Termination};

/// Bit order shared with uiTypes in platform.js.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum UiKind {
    KeyDown,
    KeyUp,
    Click,
    MouseDown,
    MouseUp,
    MouseOver,
    MouseOut,
    MouseEnter,
    MouseLeave,
    MouseMove,
    PointerDown,
    PointerUp,
    PointerMove,
    PointerOver,
    PointerOut,
    PointerEnter,
    PointerLeave,
    PointerCancel,
    Wheel,
    Scroll,
    Focus,
    Blur,
    FocusIn,
    FocusOut,
}

impl UiKind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::KeyDown => "keydown",
            Self::KeyUp => "keyup",
            Self::Click => "click",
            Self::MouseDown => "mousedown",
            Self::MouseUp => "mouseup",
            Self::MouseOver => "mouseover",
            Self::MouseOut => "mouseout",
            Self::MouseEnter => "mouseenter",
            Self::MouseLeave => "mouseleave",
            Self::MouseMove => "mousemove",
            Self::PointerDown => "pointerdown",
            Self::PointerUp => "pointerup",
            Self::PointerMove => "pointermove",
            Self::PointerOver => "pointerover",
            Self::PointerOut => "pointerout",
            Self::PointerEnter => "pointerenter",
            Self::PointerLeave => "pointerleave",
            Self::PointerCancel => "pointercancel",
            Self::Wheel => "wheel",
            Self::Scroll => "scroll",
            Self::Focus => "focus",
            Self::Blur => "blur",
            Self::FocusIn => "focusin",
            Self::FocusOut => "focusout",
        }
    }
}

/// A scheduling hint only. The browser still decides which inputs to admit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UiInterest(u32);

impl UiInterest {
    pub fn has(self, kind: UiKind) -> bool {
        self.0 & (1 << (kind as u8)) != 0
    }

    pub(crate) fn from_mask(value: f64) -> Result<Self, Termination> {
        let mask = value as u32;
        if f64::from(mask) != value || mask >= (1 << (UiKind::FocusOut as u8 + 1)) {
            return Err(Fault::Corrupt.into());
        }
        Ok(Self(mask))
    }
}

/// Coordinates in CSS pixels and wheel deltas in lines.
#[derive(Clone, Copy, Debug, Default)]
pub struct UiEvent {
    pub client_x: f64,
    pub client_y: f64,
    pub page_x: f64,
    pub page_y: f64,
    pub button: i16,
    pub buttons: u16,
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
    pub delta_x: f64,
    pub delta_y: f64,
}

impl UiEvent {
    pub(crate) fn args(
        self,
        kind: UiKind,
        id: NodeId,
        activation: Option<NodeId>,
    ) -> [Argument<'static>; 12] {
        let flags = u8::from(self.shift)
            | (u8::from(self.ctrl) << 1)
            | (u8::from(self.alt) << 2)
            | (u8::from(self.meta) << 3);
        [
            Argument::Text(kind.name()),
            Argument::Number(id.index() as f64),
            Argument::Number(activation.map_or(-1.0, |id| id.index() as f64)),
            Argument::Number(self.client_x),
            Argument::Number(f64::from(flags)),
            Argument::Number(self.client_y),
            Argument::Number(self.page_x),
            Argument::Number(self.page_y),
            Argument::Number(f64::from(self.button)),
            Argument::Number(f64::from(self.buttons)),
            Argument::Number(self.delta_x),
            Argument::Number(self.delta_y),
        ]
    }
}
