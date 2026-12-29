//! The window selects page keys and runs default actions after dispatch.
//! A focus change never retargets a queued key to the document.
use super::{App, Cow, Event, Follow, NodeId, Origin};
use crate::app::{Action, Focus};
use crate::document::script::{Key, KeyName};
use td_alloc::{Budget, BudgetVec};
use td_page::controls::Public;

mod physical;
pub(super) use physical::Down;
const MAX_WAITING: usize = 32;

#[derive(Clone, Copy)]
struct Press {
    target: NodeId,
    key: Key,
    scroll: Option<&'static str>,
}

fn page_press(chord: &str, repeat: bool, target: NodeId) -> Option<Press> {
    // Browser commands, selection and shortcuts stay local.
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
                key: Key::press(KeyName::Character(c), false, repeat),
                scroll: None,
            });
        }
    };
    Some(Press {
        target,
        key: Key::press(KeyName::Named(name), chord == "S-space", repeat),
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
    fn key_press(&self, chord: &str, repeat: bool) -> Option<Press> {
        let target = self.key_target()?;
        if self.focused_control().is_none() {
            return page_press(chord, repeat, target);
        }
        let name = match self.current.doc.page()?.tree.public(target)? {
            Public::Checkbox(_) if matches!(chord, "space" | " ") => KeyName::Named(" "),
            Public::Checkbox(_) => return None,
            Public::Text(_) => match chord {
                "Backspace" => KeyName::Named("Backspace"),
                "Delete" => KeyName::Named("Delete"),
                "Left" => KeyName::Named("ArrowLeft"),
                "Right" => KeyName::Named("ArrowRight"),
                "Home" => KeyName::Named("Home"),
                "End" => KeyName::Named("End"),
                "space" => KeyName::Named(" "),
                _ => match Action::from_chord(chord)? {
                    Action::Insert(c) => KeyName::Character(c),
                    _ => return None,
                },
            },
        };
        Some(Press {
            target,
            key: Key::press(name, false, repeat),
            scroll: None,
        })
    }

    fn key_target(&self) -> Option<NodeId> {
        if self.focus != Focus::Page
            || self.window_blurred
            || self.menu.is_some()
            || self.switcher.is_some()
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
                match laid.tree().public(target)? {
                    Public::Text(_) if self.current.field.as_ref()?.node == target => {}
                    Public::Checkbox(_) => {}
                    _ => return None,
                }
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
            Origin::Reset(_) => None,
            Origin::Click(c) => Some(c),
            Origin::Background(next) => next.click.as_ref(),
        };
        let Some(click) = click else {
            return false;
        };
        if self.focus != Focus::Page || self.blocked_by_prompt() || !click.hold_input {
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
                            | "C-S-h"
                            | "C-Home"
                            | "C-End"
                            | "C-S-Home"
                            | "C-S-End"
                            | "S-Up"
                            | "S-Down"
                            | "S-n"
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
        // Do not open an editor over the state a pending reset will clear.
        if matches!(chord, "Tab" | "S-Tab")
            && self.focus == Focus::Page
            && self
                .current
                .task
                .as_ref()
                .is_some_and(|task| matches!(task.origin, Origin::Reset(_)))
        {
            self.message = Some(Cow::Borrowed("form reset pending: try Tab again"));
            return true;
        }
        // Never submit an old value ahead of its pending edit. Nor may
        // the worker replay a Return gesture on a later form.
        if self.current.task.is_some()
            && self.focus == Focus::Page
            && !self.blocked_by_prompt()
            && matches!(chord, "Return" | "space")
            && self.focused_control().is_some_and(|id| {
                use td_page::controls::{self, Press};
                let Some(page) = self.current.doc.page() else {
                    return false;
                };
                controls::form_owner(&page.tree, id).is_some()
                    && (matches!(
                        controls::press(page.tree.document(), id),
                        Some(Press::Submit)
                    ) || chord == "Return"
                        && self.current.field.as_ref().is_some_and(|field| !field.area))
            })
        {
            self.message = Some(Cow::Borrowed(if chord == "Return" {
                "page busy: press Enter again after editing"
            } else {
                "page busy: press Space again after editing"
            }));
            return true;
        }
        let Some(mut key) = self.key_press(chord, repeat) else {
            return false;
        };
        if let Some((evdev, held)) = self.physical {
            if repeat && !self.current.ui.down.repeating(evdev, key.target) {
                return true;
            }
            key.key.code = physical::code(evdev);
            key.key.shift = held.shift;
            key.key.ctrl = held.control;
            key.key.alt = held.alt;
        }
        if let Some(task) = self.current.task.as_mut() {
            let Some(next) = task.background() else {
                return false;
            };
            next.click = None;
            if next.keys.enqueue(key, &self.window_budget).is_none() {
                self.message = Some(Cow::Borrowed("Page key queue full"));
                return true;
            }
            self.message = None;
        } else {
            self.message = None;
            self.post_key(key, None);
        }
        if let Some((evdev, _)) = self.physical.filter(|_| !repeat) {
            self.remember_press(evdev, key);
        }
        true
    }

    fn post_key(&mut self, key: Press, waiting: Option<BudgetVec<Press>>) {
        let keys = Keys {
            current: Some(key),
            waiting,
        };
        let kind = if key.key.up {
            td_js_web::UiKind::KeyUp
        } else {
            td_js_web::UiKind::KeyDown
        };
        if !self.listens(kind) {
            return self.finish_key(keys, false, None);
        }
        self.post_background(
            Event::Key(key.target, key.key),
            Follow {
                keys,
                ..Follow::default()
            },
        );
    }

    pub(super) fn finish_key(
        &mut self,
        mut keys: Keys,
        prevented: bool,
        window: Option<td_js_web::WindowRequests>,
    ) {
        if let Some(key) = keys.current {
            if Some(key.target) != self.key_target() {
                // The target left the focus ring. Discard its default
                // and queued keys, but keep the handler's requests.
                keys.waiting = None;
            } else if !prevented && !key.key.up {
                if let Some(chord) = key.scroll {
                    self.page_key(chord);
                    self.redraw = true;
                } else if self.focused_control().is_some() {
                    let mut buf = [0; 4];
                    let chord = match key.key.name {
                        KeyName::Character(c) => &*c.encode_utf8(&mut buf),
                        KeyName::Named(" ") => "space",
                        KeyName::Named("ArrowLeft") => "Left",
                        KeyName::Named("ArrowRight") => "Right",
                        KeyName::Named(name) => name,
                    };
                    if self.current.field.is_some() {
                        self.field_key(chord, &mut td_ui::window::NoClipboard);
                    } else if chord == "space" {
                        self.page_key(chord);
                    }
                    if let Some(task) = self.current.task.as_mut() {
                        if let Origin::Background(follow) = &mut task.origin {
                            follow.keys.waiting = keys.waiting.take();
                        }
                    }
                }
            }
        }
        // The edit belongs to the original field. A queued release
        // must see the new focus or be discarded with the held keys.
        if let Some(requests) = window {
            // Permission was checked before publication. Retire the
            // public editor if this very task removed its focus stop.
            if self.current.field.is_some() && self.focused().is_none() {
                self.track_field();
            }
            self.apply_window_requests(requests);
        }
        if self.current.task.is_some() {
            return;
        }
        if let Some(next) = keys.waiting.as_mut().and_then(|queue| queue.remove(0)) {
            if Some(next.target) == self.key_target() {
                self.post_key(next, keys.waiting);
            }
        }
    }
}
