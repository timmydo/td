//! Shortcut spelling for key lists, using the translator's command names.

/// A key, or keys read together, and what it does. A row with empty keys
/// is a sentence of prose, or with an empty description too a spacer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Row {
    pub keys: &'static str,
    pub what: &'static str,
}

/// A row from a `(keys, what)` pair, for a program's constant tables.
pub const fn row((keys, what): (&'static str, &'static str)) -> Row {
    Row { keys, what }
}

/// The full spelling check for keymap shortcuts.
pub fn keymap_problem(keys: &str) -> Option<&'static str> {
    (!spelled(keys)).then_some("keys not spelled as the keymap spells them")
}

/// A program with its own key names still uses unspaced separators.
pub fn style_problem(keys: &str) -> Option<&'static str> {
    (keys.contains(" /") || keys.contains("/ ")).then_some("alternatives joined by a spaced `/`")
}

/// Check one section in display order. Pass [keymap_problem] for keymap
/// spelling or [style_problem] for menu labels. Only nonempty keys reach
/// that check. The caller decides how to write or retain each diagnostic.
pub fn check(
    title: &str,
    rows: &[Row],
    keys_problem: impl Fn(&str) -> Option<&'static str>,
    mut report: impl FnMut(core::fmt::Arguments<'_>),
) {
    if !title.chars().next().is_some_and(char::is_uppercase) {
        report(format_args!(
            "section {title:?}: title does not start with an upper-case letter"
        ));
    }
    for (index, row) in rows.iter().enumerate() {
        let number = index + 1;
        let keys = row.keys;
        if letter_first(row.what) {
            report(format_args!(
                "section {title:?} row {number} keys {keys:?}: description starts with \
                     a one-letter word, a key or a variable the list would capitalise"
            ));
        }
        if keys.is_empty() {
            continue;
        }
        if let Some(problem) = keys_problem(keys) {
            report(format_args!(
                "section {title:?} row {number} keys {keys:?}: {problem}"
            ));
        }
        if row.what.trim().is_empty() {
            report(format_args!(
                "section {title:?} row {number} keys {keys:?}: blank description"
            ));
        }
    }
}

/// Whether `what`'s first word is one letter other than `a` or `A`: a
/// key's name or a variable, which `sentence` would capitalise.
fn letter_first(what: &str) -> bool {
    let first = what.split_whitespace().next().unwrap_or_default();
    let mut chars = first.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some(c), None) if c.is_ascii_alphabetic() && !c.eq_ignore_ascii_case(&'a')
    )
}

/// How a keys cell writes the space bar, which the keymap spells `" "`
/// unmodified.
pub const SPACE: &str = "Space";
/// The words a keys cell may use, each whole, for what is not one key.
pub const WORDS: &[&str] = &[
    "a character",
    "characters",
    "any other key",
    "click",
    "C-click",
    "S-click",
    "double-click",
    "drag",
    "wheel",
    "arrows",
    "S-arrows",
    "C-arrows",
];

/// Whether `cell` is keys as the keymap spells them: alternatives joined
/// by an unspaced `/`, each one of `WORDS` whole or a sequence of items
/// joined by one space, each item a chord or a range `A..B` of two
/// chords. A chord is the prefixes `C-`, `M-`, `S-` in that order, then
/// a key name the keymap emits, `SPACE`, or one printable ASCII
/// character. As the keymap spells them, `S-` with a character needs
/// `C-` or `M-` beside it (Shift alone types the shifted character), and
/// a letter under `C-` or `M-` is lower-case. The `/` key stands alone:
/// unmodified, it is a whole cell.
pub fn spelled(cell: &str) -> bool {
    if cell == "/" {
        return true;
    }
    let mut rest = cell;
    loop {
        let after = match WORDS.iter().find_map(|word| {
            rest.strip_prefix(word)
                .filter(|after| after.is_empty() || after.starts_with('/'))
        }) {
            Some(after) => after,
            None => match sequence(rest) {
                Some(after) => after,
                None => return false,
            },
        };
        if after.is_empty() {
            return true;
        }
        match after.strip_prefix('/') {
            Some(next) if !next.is_empty() => rest = next,
            _ => return false,
        }
    }
}

/// Items joined by one space, up to the end or a `/`; what follows.
fn sequence(text: &str) -> Option<&str> {
    let mut rest = item(text)?;
    while let Some(next) = rest.strip_prefix(' ') {
        rest = item(next)?;
    }
    Some(rest)
}

/// A chord, or a range of two; what follows.
fn item(text: &str) -> Option<&str> {
    let rest = chord(text)?;
    match rest.strip_prefix("..") {
        Some(next) => chord(next),
        None => Some(rest),
    }
}

/// A chord as the keymap spells it; what follows.
fn chord(text: &str) -> Option<&str> {
    let mut rest = text;
    let mut held = [false; 3];
    for (mark, slot) in ["C-", "M-", "S-"].into_iter().zip(held.iter_mut()) {
        if let Some(after) = rest.strip_prefix(mark) {
            *slot = true;
            rest = after;
        }
    }
    let [control, alt, shift] = held;
    // A name is a run of letters and digits; any other character is one
    // key by itself.
    let run = rest
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    let length = match run {
        0 => rest.chars().next()?.len_utf8(),
        run => run,
    };
    let (name, after) = rest.split_at_checked(length)?;
    let named = crate::keyboard::is_command(name);
    let character = match name.as_bytes() {
        [byte] if byte.is_ascii_graphic() => Some(char::from(*byte)),
        _ => None,
    };
    let typed = character.is_some() || name == SPACE;
    let fits = if named {
        true
    } else if typed {
        let chorded = control || alt;
        (!shift || chorded)
            && !(chorded && character.is_some_and(|c| c.is_ascii_uppercase()))
            && !(character == Some('/') && !(control || alt || shift))
    } else {
        false
    };
    fits.then_some(after)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_caller_can_count_problems_without_storing_messages() {
        let rows = [
            row(("", "")),
            row(("", "x moves")),
            row(("Ctrl+N", "new")),
            row(("q / Escape", "")),
        ];
        for (rule, expected) in [(keymap_problem as fn(&str) -> _, 4), (style_problem, 3)] {
            let mut count = 0;
            check("Édition", &rows, rule, |_| count += 1);
            assert_eq!(count, expected);
        }
    }

    #[test]
    fn a_modified_slash_is_a_key_even_next_to_a_separator() {
        for cell in [
            "/",
            "C-/",
            "M-//C-/",
            "C-M-S-//Space",
            "C-/ C-x",
            "C-/..M-/",
        ] {
            assert!(spelled(cell), "{cell}");
        }
        for cell in ["//", "/a", "a//", "C-//", "C-///x", "S-/", "M-C-/", "C-/ /"] {
            assert!(!spelled(cell), "{cell}");
        }
    }

    #[test]
    fn words_are_whole_alternatives() {
        for word in WORDS {
            assert!(spelled(&format!("F1/{word}/C-x C-s")), "{word}");
            assert!(!spelled(&format!("{word} x")), "{word}");
            assert!(!spelled(&format!("{word}..F1")), "{word}");
        }
    }
}
