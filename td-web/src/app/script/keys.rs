//! The window selects page keys and runs default actions after dispatch.
//! A focus change never retargets a queued key to the document.
use super::{App, Cow, Event, Follow, NodeId, Origin};
use crate::app::{Action, Focus};
use crate::document::script::{Key, KeyName};
use td_alloc::{Budget, BudgetVec};

const MAX_WAITING: usize = 32;

#[derive(Clone, Copy)]
struct Press {
    target: NodeId,
    key: Key,
    scroll: Option<&'static str>,
}

fn press(chord: &str, repeat: bool, target: NodeId) -> Option<Press> {
    // Browser commands, selection, shortcuts and form keys stay local.
    let (name, scroll) = match chord {
        "Up" => ("ArrowUp", "Up"),
        "Down" => ("ArrowDown", "Down"),
        "Left" => ("ArrowLeft", "Left"),
        "Right" => ("ArrowRight", "Right"),
        "PageUp" => ("PageUp", "PageUp"),
        "PageDown" => ("PageDown", "PageDown"),
        "Home" => ("Home", "Home"),
        "End" => ("End", "End"),
        "space" | " " => (" ", "space"),
        "S-space" => (" ", "S-space"),
        "/" | "?" | "n" | "N" => return None,
        _ => {
            let Some(Action::Insert(c)) = Action::from_chord(chord) else {
                return None;
            };
            return Some(Press {
                target,
                key: Key {
                    name: KeyName::Character(c),
                    shift: false,
                    repeat,
                },
                scroll: None,
            });
        }
    };
    Some(Press {
        target,
        key: Key {
            name: KeyName::Named(name),
            shift: chord == "S-space",
            repeat,
        },
        scroll: Some(scroll),
    })
}

#[derive(Default)]
pub(super) struct Keys {
    current: Option<Press>,
    waiting: Option<BudgetVec<Press>>,
}

impl Keys {
    fn enqueue(&mut self, key: Press, memory: &Budget) -> Option<()> {
        if self.waiting.is_none() {
            self.waiting = Some(BudgetVec::new(memory).ok()?);
        }
        let queue = self.waiting.as_mut()?;
        if queue.len() >= MAX_WAITING {
            return None;
        }
        queue.try_push(key).ok()
    }
}

impl App {
    fn key_target(&self) -> Option<NodeId> {
        if self.focus != Focus::Page
            || self.current.field.is_some()
            || self.blocked_by_prompt()
            || self.loading.is_some()
            || self.gesture.held()
            || !self.current.doc.script.as_ref()?.running()
        {
            return None;
        }
        let laid = self.current.laid()?;
        if self.current.view.focus.is_some() {
            let target = self.focused()?;
            if self.focused_control().is_some() {
                return None;
            }
            return Some(target);
        }
        Some(laid.tree().document().root())
    }

    // Text arriving during a field click may already be private, even
    // when the first character is also a browser command such as "/".
    pub(in crate::app) fn pending_field_input(&self, input: &crate::app::Input<'_>) -> bool {
        use crate::app::Input;
        let Some(task) = self.current.task.as_ref() else {
            return false;
        };
        let click = match &task.origin {
            Origin::Click(c) => Some(c),
            Origin::Background(next) => next.click.as_ref(),
        };
        let Some(click) = click else {
            return false;
        };
        let target = match click.action {
            super::Action::Link(node, _) => node,
            super::Action::Plain => click.target,
        };
        if self.focus != Focus::Page
            || self.blocked_by_prompt()
            || !self
                .current
                .doc
                .page()
                .is_some_and(|page| td_page::controls::ringed(page.tree.document(), target))
        {
            return false;
        }
        match input {
            Input::Paste(_) => true,
            Input::Key { chord, .. } => {
                Action::from_chord(chord).is_some()
                    || matches!(
                        *chord,
                        "Return"
                            | "space"
                            | "S-space"
                            | "C-v"
                            | "C-x"
                            | "C-c"
                            | "Up"
                            | "Down"
                            | "PageUp"
                            | "PageDown"
                    )
            }
            _ => false,
        }
    }

    pub(in crate::app) fn script_key(&mut self, chord: &str, repeat: bool) -> bool {
        let Some(key) = self
            .key_target()
            .and_then(|target| press(chord, repeat, target))
        else {
            return false;
        };
        if let Some(task) = self.current.task.as_mut() {
            let Origin::Background(next) = &mut task.origin else {
                return false;
            };
            next.click = None;
            self.message = next
                .keys
                .enqueue(key, &self.window_budget)
                .is_none()
                .then_some(Cow::Borrowed("Page key queue full"));
        } else {
            self.message = None;
            self.post_key(key, None);
        }
        true
    }

    fn post_key(&mut self, key: Press, waiting: Option<BudgetVec<Press>>) {
        let keys = Keys {
            current: Some(key),
            waiting,
        };
        self.post_background(
            Event::Key(key.target, key.key),
            Follow { click: None, keys },
        );
    }

    pub(super) fn finish_key(&mut self, mut keys: Keys, prevented: bool) {
        if let Some(key) = keys.current {
            if Some(key.target) != self.key_target() {
                return;
            }
            if let Some(chord) = key.scroll.filter(|_| !prevented) {
                self.page_key(chord);
                self.redraw = true;
            }
        }
        if let Some(next) = keys.waiting.as_mut().and_then(|queue| queue.remove(0)) {
            if Some(next.target) == self.key_target() {
                self.post_key(next, keys.waiting);
            }
        }
    }
}
