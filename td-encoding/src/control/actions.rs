//! Grammar for the action table exposed by the driving protocol.

use core::fmt;

/// Maximum decoded size of a key chord.
pub const KEY_BYTES: usize = 32;

/// One row of a consumer's action table: the name `action` takes, the
/// chord its keyboard binds by default, the argument shape and the help
/// line, so an agent reads the table instead of guessing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Binding {
    pub name: &'static str,
    pub chord: Option<&'static str>,
    pub arguments: &'static str,
    pub help: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BindingError {
    Name(&'static str),
    MissingHelp(&'static str),
    NonPrintable(&'static str, &'static str),
    Chord(&'static str, &'static str),
    DuplicateName(&'static str),
    DuplicateChord(&'static str, &'static str, &'static str),
}

impl fmt::Display for BindingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name(name) => write!(f, "action name `{name}` is outside the code grammar"),
            Self::MissingHelp(name) => write!(f, "action `{name}` has no help line"),
            Self::NonPrintable(name, field) => {
                write!(f, "action `{name}` {field} is not printable ASCII")
            }
            Self::Chord(name, chord) => write!(
                f,
                "action `{name}` chord `{chord}` is outside the key bound"
            ),
            Self::DuplicateName(name) => write!(f, "action name `{name}` is bound twice"),
            Self::DuplicateChord(chord, first, second) => {
                write!(f, "chord `{chord}` binds both `{first}` and `{second}`")
            }
        }
    }
}

impl core::error::Error for BindingError {}

pub fn valid_chord(chord: &str) -> bool {
    !chord.is_empty() && chord.len() <= KEY_BYTES && !chord.chars().any(char::is_control)
}

/// Check the consumer's table once, retaining the first diagnostic.
pub fn check(bindings: &[Binding]) -> Result<(), BindingError> {
    use BindingError::*;
    for (index, binding) in bindings.iter().enumerate() {
        let name = binding.name;
        if !super::valid_code(name) {
            return Err(Name(name));
        }
        if binding.help.is_empty() {
            return Err(MissingHelp(name));
        }
        for (field, text) in [("arguments", binding.arguments), ("help", binding.help)] {
            if !text.bytes().all(|b| (b' '..=b'~').contains(&b)) {
                return Err(NonPrintable(name, field));
            }
        }
        if let Some(chord) = binding.chord {
            if !valid_chord(chord) {
                return Err(Chord(name, chord));
            }
        }
        for earlier in bindings.iter().take(index) {
            if earlier.name == name {
                return Err(DuplicateName(name));
            }
            if let Some(chord) = binding.chord {
                if earlier.chord == Some(chord) {
                    return Err(DuplicateChord(chord, earlier.name, name));
                }
            }
        }
    }
    Ok(())
}

/// The action a chord is bound to, if any.
pub fn bound<'a>(bindings: &'a [Binding], chord: &str) -> Option<&'a Binding> {
    bindings.iter().find(|binding| binding.chord == Some(chord))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chord_limit_counts_utf8_bytes_and_rejects_controls() {
        assert!(valid_chord(&"é".repeat(KEY_BYTES / 2)));
        assert!(!valid_chord(&format!("{}a", "é".repeat(KEY_BYTES / 2))));
        assert!(!valid_chord("a\u{85}b"));
        assert!(!valid_chord(""));
    }
}
