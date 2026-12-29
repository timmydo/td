//! Native key identity is retained only for presses the page was allowed to see.
use super::{App, Cow, Key, NodeId, Press};
use td_alloc::BudgetVec;
use td_ui::{
    keyboard::Held,
    window::{Clipboard, Flow, Handler, Input},
};

#[derive(Default)]
pub(in crate::app) struct Down(Option<BudgetVec<(u32, Press)>>);

impl Down {
    fn forget(&mut self, evdev: u32) -> Option<Press> {
        let keys = self.0.as_mut()?;
        let index = keys.iter().position(|(code, _)| *code == evdev)?;
        keys.remove(index).map(|(_, p)| p)
    }
    pub(super) fn repeating(&self, evdev: u32, target: NodeId) -> bool {
        self.0.as_ref().is_some_and(|keys| {
            keys.iter()
                .any(|(id, p)| *id == evdev && p.target == target)
        })
    }
}

impl App {
    pub(in crate::app) fn key_from_seat(
        &mut self,
        evdev: u32,
        chord: &str,
        repeat: bool,
        held: Held,
        board: &mut dyn Clipboard,
    ) -> Flow {
        if !repeat {
            self.current.ui.down.forget(evdev);
        }
        self.physical = Some((evdev, held));
        let flow = self.input(Input::Key { chord, repeat }, board);
        self.physical = None;
        flow
    }

    pub(super) fn remember_press(&mut self, evdev: u32, press: Press) {
        let down = &mut self.current.ui.down.0;
        if down.is_none() {
            *down = BudgetVec::new(&self.window_budget).ok();
        }
        if !down.as_mut().is_some_and(|keys| {
            keys.len() < super::MAX_WAITING && keys.try_push((evdev, press)).is_ok()
        }) {
            self.message = Some(Cow::Borrowed("page busy: key release omitted"));
        }
    }

    pub(in crate::app) fn release_page_key(&mut self, evdev: u32, held: Held) {
        let Some(press) = self.current.ui.down.forget(evdev) else {
            return;
        };
        if !self.listens(td_js_web::UiKind::KeyUp)
            || self.key_target() != Some(press.target)
            || self.pending_field_input(&Input::Paste(""))
        {
            return;
        }
        let release = Press {
            target: press.target,
            scroll: None,
            key: Key {
                up: true,
                repeat: false,
                shift: held.shift,
                ctrl: held.control,
                alt: held.alt,
                ..press.key
            },
        };
        if let Some(task) = self.current.task.as_mut() {
            let super::Origin::Background(next) = &mut task.origin else {
                return;
            };
            if next.keys.enqueue(release, &self.window_budget).is_none() {
                self.message = Some(Cow::Borrowed("Page key queue full"));
                self.redraw = true;
            }
        } else {
            self.post_key(release, None)
        }
    }
}

// Physical positions in the evdev set. Unmapped positions stay unknown.
pub(super) fn code(id: u32) -> &'static str {
    match id {
        2 => "Digit1",
        3 => "Digit2",
        4 => "Digit3",
        5 => "Digit4",
        6 => "Digit5",
        7 => "Digit6",
        8 => "Digit7",
        9 => "Digit8",
        10 => "Digit9",
        11 => "Digit0",
        12 => "Minus",
        13 => "Equal",
        14 => "Backspace",
        16 => "KeyQ",
        17 => "KeyW",
        18 => "KeyE",
        19 => "KeyR",
        20 => "KeyT",
        21 => "KeyY",
        22 => "KeyU",
        23 => "KeyI",
        24 => "KeyO",
        25 => "KeyP",
        26 => "BracketLeft",
        27 => "BracketRight",
        30 => "KeyA",
        31 => "KeyS",
        32 => "KeyD",
        33 => "KeyF",
        34 => "KeyG",
        35 => "KeyH",
        36 => "KeyJ",
        37 => "KeyK",
        38 => "KeyL",
        39 => "Semicolon",
        40 => "Quote",
        41 => "Backquote",
        43 => "Backslash",
        44 => "KeyZ",
        45 => "KeyX",
        46 => "KeyC",
        47 => "KeyV",
        48 => "KeyB",
        49 => "KeyN",
        50 => "KeyM",
        51 => "Comma",
        52 => "Period",
        53 => "Slash",
        55 => "NumpadMultiply",
        57 => "Space",
        71 => "Numpad7",
        72 => "Numpad8",
        73 => "Numpad9",
        74 => "NumpadSubtract",
        75 => "Numpad4",
        76 => "Numpad5",
        77 => "Numpad6",
        78 => "NumpadAdd",
        79 => "Numpad1",
        80 => "Numpad2",
        81 => "Numpad3",
        82 => "Numpad0",
        83 => "NumpadDecimal",
        86 => "IntlBackslash",
        98 => "NumpadDivide",
        102 => "Home",
        103 => "ArrowUp",
        104 => "PageUp",
        105 => "ArrowLeft",
        106 => "ArrowRight",
        107 => "End",
        108 => "ArrowDown",
        109 => "PageDown",
        111 => "Delete",
        _ => "",
    }
}
