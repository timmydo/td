//! Shortcut spelling for key lists, using the translator's command names.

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
