//! Bounded headless adapter for the editor dispatcher, on td-ui's
//! consecutive-frame runner: the control transport's framing until EOF.

use crate::{Error, Result};
use std::io::{self, Read, Write};
use td_ui::editor::{Controller, Event, Outcome, PointerPhase};
use td_ui::editor_keys::Profile;
use td_ui::editor_model::{Command, Selection};

use crate::control::{boolean, command_into, decimal as number, size, ControlAnswer, Reply};
pub use crate::control::{hex, unhex, MAX_FRAME, PAGE_BYTES};

fn string(value: &str) -> Result<String> {
    String::from_utf8(unhex(value)?).map_err(|_| Error::InvalidText)
}

#[derive(Default)]
pub struct Session {
    pub ui: Controller,
}

impl Session {
    /// Payload errors produce a framed error and allow the next request.
    /// Errors before a recoverable request ID use 0.
    pub fn request(&mut self, input: &[u8]) -> String {
        let mut storage = String::new();
        self.request_into(input, &mut storage);
        storage
    }

    /// Replace caller storage with one reply. An empty result means even
    /// the refusal could not be stored and the transport must stop.
    pub fn request_into(&mut self, input: &[u8], storage: &mut String) {
        td_ui::control::respond_into(input, storage, |envelope, storage| {
            let mut out = Reply::new(storage);
            if matches!(envelope.name, "state" | "text") {
                return crate::control::Request::from_envelope(envelope)
                    .map_err(|refusal| refusal.error)?
                    .response_into(&self.ui, &mut out);
            }
            let id = envelope.id;
            let name = envelope.name;
            let mut fields = [""; 6];
            let args = envelope.arguments_into(&mut fields)?;
            command_into(id, &mut out, || self.command(name, args))
        });
    }

    fn command(&mut self, name: &str, args: &[&str]) -> Result<ControlAnswer> {
        match (name, args) {
            ("new", []) => self.dispatch(Event::New),
            ("load", [bytes]) => self.dispatch(Event::Load(&unhex(bytes)?)),
            ("select-tab", [tab]) => self.dispatch(Event::SelectTab(number(tab)?)),
            ("set-key-profile", [profile]) => {
                let profile = match *profile {
                    "windows" => Profile::Windows,
                    "emacs" => Profile::Emacs,
                    _ => return Err(Error::InvalidArgument),
                };
                self.dispatch(Event::Profile(profile))
            }
            ("close-tab", [tab, rev]) => self.dispatch(Event::Close {
                tab: number(tab)?,
                revision: number(rev)?,
            }),
            ("key", [tab, rev, key]) => {
                let mut storage = [0; crate::control::KEY_BYTES];
                let long;
                let chord = if key.len() <= storage.len() * 2 {
                    let bytes = td_ui::control::unhex_into(key, &mut storage)?;
                    std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?
                } else {
                    // Preserve UTF-8, target and focus checks before keymap refusal.
                    long = string(key)?;
                    &long
                };
                self.dispatch(Event::Key {
                    tab: number(tab)?,
                    revision: number(rev)?,
                    chord,
                })
            }
            ("resize", [width, height, scale]) => self.dispatch(Event::Resize {
                width: size(width)?,
                height: size(height)?,
                scale: u8::try_from(number(scale)?).map_err(|_| Error::InvalidArgument)?,
            }),
            ("focus", [value]) => self.dispatch(Event::Focus(boolean(value)?)),
            ("set-line-numbers", [tab, rev, value]) => {
                let tab = number(tab)?;
                if self.ui.editor().document(tab)?.revision() != number(rev)? {
                    return Err(Error::StaleRevision);
                }
                if self.ui.editor().active() != Some(tab) {
                    return Err(Error::InvalidArgument);
                }
                self.dispatch(Event::LineNumbers(boolean(value)?))
            }
            ("tick", [now]) => self.dispatch(Event::Tick(number(now)?)),
            ("set-soft-wrap", [tab, rev, value]) => self.dispatch(Event::Wrap {
                tab: number(tab)?,
                revision: number(rev)?,
                enabled: boolean(value)?,
            }),
            ("scroll", [tab, rev, axis, direction, amount]) => {
                let amount =
                    isize::try_from(number(amount)?).map_err(|_| Error::InvalidArgument)?;
                let delta = match *direction {
                    "forward" => amount,
                    "backward" => -amount,
                    _ => return Err(Error::InvalidArgument),
                };
                let (rows, columns) = match *axis {
                    "rows" => (delta, 0),
                    "columns" => (0, delta),
                    _ => return Err(Error::InvalidArgument),
                };
                self.dispatch(Event::Scroll {
                    tab: number(tab)?,
                    revision: number(rev)?,
                    rows,
                    columns,
                })
            }
            ("pointer", [tab, rev, phase, x, y, extend]) => {
                let phase = match *phase {
                    "press" => PointerPhase::Press,
                    "move" => PointerPhase::Move,
                    "release" => PointerPhase::Release,
                    _ => return Err(Error::InvalidArgument),
                };
                // Replay coordinates are unsigned surface pixels. A native
                // adapter may supply signed out-of-surface motion directly.
                let x = i64::try_from(number(x)?).map_err(|_| Error::InvalidArgument)?;
                let y = i64::try_from(number(y)?).map_err(|_| Error::InvalidArgument)?;
                self.dispatch(Event::Pointer {
                    tab: number(tab)?,
                    revision: number(rev)?,
                    phase,
                    x,
                    cell_x: x,
                    y,
                    extend: boolean(extend)?,
                })
            }
            (_, [tab, revision, rest @ ..]) => {
                let command = match (name, rest) {
                    ("select-range", [anchor, caret]) => Command::Select(Selection {
                        anchor: size(anchor)?,
                        caret: size(caret)?,
                    }),
                    ("insert", [value]) => Command::Insert(string(value)?),
                    ("delete", []) => Command::Delete,
                    ("backspace", []) => Command::Backspace,
                    ("undo", []) => Command::Undo,
                    ("redo", []) => Command::Redo,
                    ("fill-paragraph", []) => Command::FillParagraph,
                    ("set-auto-fill", [value]) => Command::AutoFill(boolean(value)?),
                    ("set-fill-column", [value]) => Command::FillColumn(size(value)?),
                    ("go-to-line", [value]) => Command::GoToLine(size(value)?),
                    ("find", [needle, backward, wrap]) => Command::Find {
                        needle: string(needle)?,
                        backward: boolean(backward)?,
                        wrap: boolean(wrap)?,
                    },
                    ("replace", [needle, replacement]) => Command::ReplaceAll {
                        needle: string(needle)?,
                        replacement: string(replacement)?,
                    },
                    _ => return Err(Error::Protocol),
                };
                let id = number(tab)?;
                self.ui.dispatch(Event::Edit {
                    tab: id,
                    revision: number(revision)?,
                    command,
                })?;
                Ok(ControlAnswer::Number(
                    self.ui.editor().document(id)?.revision(),
                ))
            }
            _ => Err(Error::Protocol),
        }
    }

    fn dispatch(&mut self, event: Event<'_>) -> Result<ControlAnswer> {
        Ok(match self.ui.dispatch(event)? {
            Outcome::Created(id) => ControlAnswer::Number(id),
            Outcome::Prefix => ControlAnswer::Prefix,
            Outcome::Request {
                name,
                tab,
                revision,
            } => ControlAnswer::Request {
                name,
                tab,
                revision,
            },
            Outcome::Changed | Outcome::Ignored => ControlAnswer::Done,
        })
    }
}

pub fn run(input: &mut impl Read, output: &mut impl Write) -> io::Result<()> {
    let mut session = Session::default();
    td_ui::replay::run_reusing(
        input,
        output,
        &mut Vec::new(),
        &mut String::new(),
        |bytes, out| session.request_into(bytes, out),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn replay_uses_the_same_logical_line_command_and_refuses_bad_arguments() {
        let mut session = Session::default();
        session
            .ui
            .dispatch(Event::Load("é\nnext".as_bytes()))
            .unwrap();
        assert!(session
            .request(b"1\t1\tgo-to-line\t1\t0\t2")
            .contains("\tok\t"));
        assert_eq!(
            session.ui.editor().document(1).unwrap().selection().caret,
            3
        );
        for command in [
            "1\t2\tgo-to-line\t1\t0\t0",
            "1\t3\tgo-to-line\t1\t0\t3",
            "1\t4\tgo-to-line\t1\t1\t1",
            "1\t5\tgo-to-line\t1\t0\t-1",
            "1\t6\tgo-to-line\t1\t0\t18446744073709551616",
            "1\t7\tgo-to-line\t1\t0\t1\textra",
        ] {
            assert!(session.request(command.as_bytes()).contains("\terror\t"));
            assert_eq!(
                session.ui.editor().document(1).unwrap().selection().caret,
                3
            );
        }
    }
}
