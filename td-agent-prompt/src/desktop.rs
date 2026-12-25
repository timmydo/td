//! The words an agent steers a desktop with. One line names a numbered
//! window of the last view and one step on it. The host checks that the
//! window is still the same one before it acts.

use crate::apps::{App, AppLayout, AppRequest};

/// What parsing asks about a host's window handle.
pub trait Tile: Copy + PartialEq {
    fn app(&self) -> &str;
    fn registry(&self) -> Option<App>;
    /// Whether this output pixel is the window's.
    fn contains(&self, x: usize, y: usize) -> bool;
}

/// The numbered windows of one view, and what the view showed of each.
#[derive(Clone, Copy)]
pub struct Choices<T> {
    pub tiles: [Option<T>; 8],
    pub layout_key: [u8; 32],
    pub terminals: usize,
    pub revisions: [u64; 8],
    pub digests: [Option<[u8; 32]>; 8],
    pub samples: [Option<u64>; 8],
    pub workspace: u8,
}

impl<T: Tile> Choices<T> {
    fn apps(&self, answer: &[u8]) -> Option<AppLayout<T>> {
        let request = AppRequest::parse(core::str::from_utf8(answer).ok()?)?;
        Some(request.bind(self.workspace, |app| {
            self.tiles
                .iter()
                .flatten()
                .copied()
                .find(|t| app.matches(t.app()) || t.registry() == Some(app))
        }))
    }

    /// An `APP` request against the actions its window offers now, `live`.
    pub fn native_request<'a>(&self, op: &'a [u8], live: &str) -> Option<(u64, &'a str)> {
        let [digit @ b'1'..=b'8', b' ', arg @ ..] = op.strip_prefix(b"APP ")? else {
            return None;
        };
        let slot = usize::from(digit.checked_sub(b'1')?);
        let payload = core::str::from_utf8(arg).ok()?.strip_suffix('|')?;
        let (rev, rest) = payload.split_once(' ')?;
        let (name, value) = rest.split_once(' ')?;
        let (current, actions) = native_offer(live)?;
        (matches!(rev.as_bytes().first(), Some(b'1'..=b'9'))
            && rev.parse::<u64>().ok()? == current
            && *self.revisions.get(slot)? == current
            && actions.split(' ').any(|a| a == name)
            && payload.len() <= 288
            && value.len() <= 240
            && value.bytes().all(|b| (32..=126).contains(&b)))
        .then_some((current, payload))
    }
}

/// An answer up to its padding, which must be all zeros.
pub fn action_text(answer: &[u8]) -> Option<&[u8]> {
    let end = answer.iter().position(|b| *b == 0).unwrap_or(answer.len());
    if answer.get(end..)?.iter().any(|b| *b != 0) {
        return None;
    }
    Some(answer.get(..end)?.trim_ascii())
}

/// The revision and action names on the first line of a window's text.
pub fn native_offer(text: &str) -> Option<(u64, &str)> {
    let header = text.lines().next()?.strip_prefix("Actions ")?;
    let (revision, names) = header.split_once(' ')?;
    let revision = revision.parse::<u64>().ok()?;
    (revision != 0
        && (1..=160).contains(&names.len())
        && names.split(' ').all(|name| {
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        }))
    .then_some((revision, names))
}

/// A terminal's view number and its text, when the text has a numbered row
/// that is not blank. A header or a selection alone is not a read.
pub fn terminal_view(text: &str) -> Option<(u64, &str)> {
    let (header, text) = text.split_once('\n')?;
    let view = header.strip_prefix("Terminal view ")?.parse().ok()?;
    text.lines()
        .any(|line| {
            line.split_once(' ').is_some_and(|(row, content)| {
                row.parse::<u32>().is_ok_and(|n| n > 0) && !content.trim().is_empty()
            })
        })
        .then_some((view, text))
}

/// What a `KEYS` request types, and what it ends with. The suffix preserves
/// trailing spaces through `action_text`'s trimming.
pub fn terminal_keys(op: &[u8]) -> Option<(&str, &'static str)> {
    let [b'1'..=b'8', b' ', arg @ ..] = op.strip_prefix(b"KEYS ")? else {
        return None;
    };
    let (text, mode) = core::str::from_utf8(arg).ok()?.rsplit_once('|')?;
    let enter = match mode {
        "enter" => "\r",
        "type" if !text.is_empty() => "",
        _ => return None,
    };
    if text.len() > 240 || !text.bytes().all(|b| (32..=126).contains(&b)) {
        return None;
    }
    Some((text, enter))
}

pub enum DesktopAction<'a, T> {
    Apps(AppLayout<T>),
    Window(T, Step<'a>),
}

pub enum Step<'a> {
    Focus,
    Wait,
    Keys {
        typing: bool,
        command: &'a [u8],
        digest: [u8; 32],
    },
    Page {
        down: bool,
        baseline: u64,
    },
    Pointer(Aim),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Aim {
    pub x: usize,
    pub y: usize,
    pub click: bool,
    pub digest: [u8; 32],
}

impl<'a, T: Tile> DesktopAction<'a, T> {
    pub fn parse(choices: Choices<T>, answer: &'a [u8]) -> Option<Self> {
        let answer = action_text(answer)?;
        if let Some(layout) = choices.apps(answer) {
            return Some(Self::Apps(layout));
        }
        let mut words = answer.split(|b| *b == b' ');
        let action = words.next()?;
        let [index] = words.next()? else { return None };
        let slot = usize::from(index.checked_sub(b'1')?);
        let target = (*choices.tiles.get(slot)?)?;
        if matches!(target.app(), "td-term" | "installed") {
            return None;
        }
        if matches!(action, b"CHORD" | b"TYPE") {
            let command = answer.get(action.len() + 3..)?;
            if !(1..=240).contains(&command.len())
                || !command.iter().all(|b| (32..=126).contains(b))
            {
                return None;
            }
            return Some(Self::Window(
                target,
                Step::Keys {
                    typing: action == b"TYPE",
                    command,
                    digest: (*choices.digests.get(slot)?)?,
                },
            ));
        }
        let step = match action {
            b"FOCUS" => Step::Focus,
            b"WAIT" => Step::Wait,
            b"UP" | b"DOWN" => Step::Page {
                down: action == b"DOWN",
                baseline: (*choices.samples.get(slot)?)?,
            },
            b"POINT" | b"CLICK" => {
                let coordinate = |s: &[u8]| {
                    if s.len() > 5 || !s.iter().all(u8::is_ascii_digit) {
                        return None;
                    }
                    core::str::from_utf8(s).ok()?.parse::<usize>().ok()
                };
                let x = coordinate(words.next()?)?;
                let y = coordinate(words.next()?)?;
                if !target.contains(x, y) {
                    return None;
                }
                Step::Pointer(Aim {
                    x,
                    y,
                    click: action == b"CLICK",
                    digest: (*choices.digests.get(slot)?)?,
                })
            }
            _ => return None,
        };
        if words.next().is_some() {
            return None;
        }
        Some(Self::Window(target, step))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::panic, clippy::unwrap_used)]
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq)]
    struct Window(&'static str);

    /// 100 pixels square, one hundred in from each edge.
    impl Tile for Window {
        fn app(&self) -> &str {
            self.0
        }
        fn registry(&self) -> Option<App> {
            (self.0 == "installed")
                .then(|| App::installed("notes"))
                .flatten()
        }
        fn contains(&self, x: usize, y: usize) -> bool {
            (100..200).contains(&x) && (100..200).contains(&y)
        }
    }

    fn view() -> Choices<Window> {
        Choices {
            tiles: [
                Some(Window("td-news")),
                Some(Window("td-term")),
                Some(Window("installed")),
                None,
                None,
                None,
                None,
                None,
            ],
            layout_key: [0; 32],
            terminals: 1,
            revisions: [42, 0, 0, 0, 0, 0, 0, 0],
            digests: [Some([7; 32]); 8],
            samples: [Some(9), None, None, None, None, None, None, None],
            workspace: 3,
        }
    }

    #[test]
    fn an_action_names_one_offered_window_and_one_step() {
        let step = |line: &'static str| match DesktopAction::parse(view(), line.as_bytes()) {
            Some(DesktopAction::Window(Window("td-news"), step)) => Some(step),
            _ => None,
        };
        assert!(matches!(step("FOCUS 1"), Some(Step::Focus)));
        assert!(matches!(step(" WAIT 1 "), Some(Step::Wait)));
        assert!(matches!(
            step("DOWN 1"),
            Some(Step::Page {
                down: true,
                baseline: 9
            })
        ));
        assert!(matches!(
            step("CLICK 1 100 199"),
            Some(Step::Pointer(Aim {
                x: 100,
                y: 199,
                click: true,
                ..
            }))
        ));
        assert!(matches!(
            step("TYPE 1 two words"),
            Some(Step::Keys {
                typing: true,
                command: b"two words",
                ..
            })
        ));
        for bad in [
            "",
            "NONE",
            "FOCUS",
            "FOCUS 0",
            "FOCUS 4",
            "FOCUS 9",
            "FOCUS 1 2",
            "CLICK 1 200 150",
            "CLICK 1 150",
            "CLICK 1 +150 150",
            "TYPE 1 ",
            "FOCUS 1\0x",
            // A terminal and an unknown application take no gesture.
            "FOCUS 2",
            "FOCUS 3",
        ] {
            assert!(
                DesktopAction::parse(view(), bad.as_bytes()).is_none(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_layout_binds_the_windows_already_shown() {
        for (line, app) in [("OPEN news", "td-news"), ("OPEN @notes", "installed")] {
            let Some(DesktopAction::Apps(mut layout)) =
                DesktopAction::parse(view(), line.as_bytes())
            else {
                panic!("{line} is no layout");
            };
            assert_eq!(layout.workspace, 3);
            assert_eq!(
                layout.advance(false, true),
                Ok(crate::AppStep::Focus(Window(app)))
            );
        }
    }

    #[test]
    fn an_application_action_needs_its_current_offer() {
        let live = "Actions 42 open next\nNews";
        assert_eq!(native_offer(live), Some((42, "open next")));
        assert_eq!(
            view().native_request(b"APP 1 42 open item 3|", live),
            Some((42, "42 open item 3"))
        );
        for (op, live) in [
            (b"APP 1 41 open x|".as_slice(), live),
            (b"APP 1 042 open x|", live),
            (b"APP 2 42 open x|", live),
            (b"APP 1 42 close x|", live),
            (b"APP 1 42 open x", live),
            (b"APP 1 42 open x|", "Actions 43 open\n"),
            (b"APP 1 42 open x|", "News"),
        ] {
            assert_eq!(view().native_request(op, live), None);
        }
        for bad in ["Actions 0 open", "Actions 1 Open", "Actions 1 a  b", ""] {
            assert_eq!(native_offer(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_terminal_read_has_a_row_with_words() {
        let text = "Terminal view 5\n1 $ ls";
        assert_eq!(terminal_view(text), Some((5, "1 $ ls")));
        for bad in [
            "Terminal view 5",
            "Terminal view x\n1 ls",
            "Terminal view 5\n0 ls",
            "Terminal view 5\n1  ",
            "Web view 5\n1 ls",
        ] {
            assert_eq!(terminal_view(bad), None, "{bad}");
        }
    }

    #[test]
    fn terminal_input_preserves_spaces_and_enter() {
        assert_eq!(terminal_keys(b"KEYS 1 pwd |type"), Some(("pwd ", "")));
        assert_eq!(terminal_keys(b"KEYS 2 |enter"), Some(("", "\r")));
        assert_eq!(terminal_keys(b"KEYS 2 a|enter|type"), Some(("a|enter", "")));
        for bad in [
            "KEYS 2 |type",
            "KEYS 1 exit\n|type",
            "KEYS 0 exit|enter",
            "KEYS 2 x|run",
            "KEYS 1 exit",
        ] {
            assert!(terminal_keys(bad.as_bytes()).is_none());
        }
    }
}
