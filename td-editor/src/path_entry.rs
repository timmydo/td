//! The path and name question's one line of text: the toolkit's field, the
//! keys that edit it and the part of it the minibuffer shows.

use std::fmt;
use std::ops::Range;
use td_ui::editor_keys::Profile;
use td_ui::entry_model::{Action, EntryModel, Motion, Refusal};

/// The longest path the question takes.
const BYTES: usize = 4096;
/// The characters shown of a longer one.
const SHOWN: usize = 160;
const MORE: &str = "...";

pub(crate) fn field() -> Result<EntryModel, Refusal> {
    EntryModel::new(BYTES)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Key {
    Edit(Action),
    Clear,
    Paste,
}

/// What `chord` does to the text: the field's keys, and in the Emacs
/// profile the document's motions and paste. A `confirming` question takes
/// its word typed at the end, not pasted.
pub(crate) fn key(profile: Profile, chord: &str, confirming: bool) -> Option<Key> {
    let motion = |motion| {
        Some(Key::Edit(Action::Move {
            motion,
            extend: false,
        }))
    };
    let key = match (profile, chord) {
        (_, "C-u") => Some(Key::Clear),
        (_, "Space") => Some(Key::Edit(Action::Insert(' '))),
        (Profile::Windows, "C-v") | (Profile::Emacs, "C-y") => Some(Key::Paste),
        (Profile::Emacs, "C-a") => motion(Motion::Home),
        (Profile::Emacs, "C-e") => motion(Motion::End),
        (Profile::Emacs, "C-b") => motion(Motion::Left),
        (Profile::Emacs, "C-f") => motion(Motion::Right),
        (Profile::Emacs, "M-b") => motion(Motion::WordLeft),
        (Profile::Emacs, "M-f") => motion(Motion::WordRight),
        _ => Action::from_chord(chord).map(Key::Edit),
    };
    key.filter(|key| {
        !confirming
            || matches!(
                key,
                Key::Clear | Key::Edit(Action::Insert(_) | Action::Backspace)
            )
    })
}

/// The part of a field about its caret. It displays with a `|` for the
/// caret and dots where the text goes on.
pub(crate) struct Shown<'a> {
    before: &'a str,
    after: &'a str,
    more_before: bool,
    more_after: bool,
    /// The selected characters' places in what is displayed.
    pub(crate) selected: Range<usize>,
}

impl<'a> Shown<'a> {
    pub(crate) fn of(field: &'a EntryModel) -> Self {
        let text = field.text();
        let len = text.chars().count();
        let caret = field.caret().min(len);
        let after = (len - caret).min(SHOWN / 2);
        let start = caret.saturating_sub(SHOWN - after);
        let end = (start + SHOWN).min(len);
        let byte = |column| {
            text.char_indices()
                .nth(column)
                .map_or(text.len(), |(byte, _)| byte)
        };
        let lead = if start > 0 { MORE.len() } else { 0 };
        Self {
            before: text.get(byte(start)..byte(caret)).unwrap_or_default(),
            after: text.get(byte(caret)..byte(end)).unwrap_or_default(),
            more_before: start > 0,
            more_after: end < len,
            selected: field.selection().map_or(0..0, |(low, high)| {
                // The caret is at one end, before what it follows.
                let lead = lead + usize::from(caret == low);
                let place = |column: usize| lead + column.clamp(start, end) - start;
                place(low)..place(high)
            }),
        }
    }

    /// The characters displayed.
    pub(crate) fn len(&self) -> usize {
        let more = usize::from(self.more_before) + usize::from(self.more_after);
        self.before.chars().count() + 1 + self.after.chars().count() + more * MORE.len()
    }
}

impl fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let more = |more| if more { MORE } else { "" };
        f.write_str(more(self.more_before))?;
        f.write_str(self.before)?;
        f.write_str("|")?;
        f.write_str(self.after)?;
        f.write_str(more(self.more_after))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn shown(text: &str, caret: usize, anchor: Option<usize>) -> (String, String) {
        let mut field = field().unwrap();
        field.set_text(text).unwrap();
        if let Some(anchor) = anchor {
            field.put(anchor, false);
        }
        field.put(caret, anchor.is_some());
        let shown = Shown::of(&field);
        let selected = shown.selected.clone();
        let displayed = shown.to_string();
        assert_eq!(displayed.chars().count(), shown.len());
        let marked = displayed.chars().skip(selected.start);
        let marked = marked.take(selected.len()).collect();
        (displayed, marked)
    }

    #[test]
    fn the_part_shown_holds_the_caret_and_marks_the_selection() {
        let plain = |text: &str, caret| shown(text, caret, None).0;
        assert_eq!(plain("", 0), "|");
        assert_eq!(plain("/ä/b", 4), "/ä/b|");
        assert_eq!(plain("/ä/b", 2), "/ä|/b");
        assert_eq!(plain("/ä/b", 0), "|/ä/b");
        assert_eq!(shown("/ä/b", 4, Some(1)), ("/ä/b|".into(), "ä/b".into()));
        assert_eq!(shown("/ä/b", 1, Some(4)), ("/|ä/b".into(), "ä/b".into()));
        let whole = "x".repeat(SHOWN);
        for caret in 0..=SHOWN {
            assert_eq!(plain(&whole, caret).chars().count(), SHOWN + 1);
        }
        let long: String = (0..400)
            .map(|n| char::from(b'a' + (n % 26) as u8))
            .collect();
        assert_eq!(plain(&long, 400), format!("...{}|", &long[240..]));
        assert_eq!(plain(&long, 0), format!("|{}...", &long[..160]));
        assert_eq!(
            plain(&long, 200),
            format!("...{}|{}...", &long[120..200], &long[200..280])
        );
        let (_, all) = shown(&long, 400, Some(0));
        assert_eq!(all, long[240..]);
        let (_, all) = shown(&long, 0, Some(400));
        assert_eq!(all, long[..160]);
    }

    #[test]
    fn each_profile_edits_with_its_own_keys_and_a_confirmation_is_typed() {
        use Profile::{Emacs, Windows};
        let ask = |profile, chord| key(profile, chord, false);
        assert_eq!(ask(Windows, "C-v"), Some(Key::Paste));
        assert_eq!(ask(Emacs, "C-y"), Some(Key::Paste));
        assert_eq!((ask(Emacs, "C-v"), ask(Windows, "C-y")), (None, None));
        assert_eq!(
            ask(Windows, "C-a"),
            Some(Key::Edit(Action::SelectAll)),
            "Windows"
        );
        let start = Key::Edit(Action::Move {
            motion: Motion::Home,
            extend: false,
        });
        assert_eq!(
            (ask(Emacs, "C-a"), ask(Windows, "Home")),
            (Some(start), Some(start))
        );
        for profile in [Windows, Emacs] {
            assert_eq!(ask(profile, "C-u"), Some(Key::Clear));
            for chord in ["C-v", "C-y", "C-a", "Left", "Home", "Delete"] {
                assert_eq!(key(profile, chord, true), None, "{chord}");
            }
            for chord in ["D", "Backspace", "C-u"] {
                assert!(key(profile, chord, true).is_some(), "{chord}");
            }
        }
    }
}
