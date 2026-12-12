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

/// The aligned table printed by `--help actions`. Widths count Unicode scalars.
pub fn help(bindings: &[Binding]) -> impl fmt::Display + '_ {
    fn columns(row: &Binding) -> [&str; 3] {
        [
            row.name,
            row.chord.unwrap_or("-"),
            if row.arguments.is_empty() {
                "-"
            } else {
                row.arguments
            },
        ]
    }
    fmt::from_fn(move |f| {
        let mut widths = [0; 3];
        for row in bindings {
            for (width, text) in widths.iter_mut().zip(columns(row)) {
                *width = (*width).max(text.chars().count());
            }
        }
        for row in bindings {
            for (width, text) in widths.into_iter().zip(columns(row)) {
                f.write_str(text)?;
                // A dynamic formatting width above u16::MAX would panic.
                let mut padding = width.saturating_sub(text.chars().count());
                const SPACES: &str = "                                ";
                while padding >= SPACES.len() {
                    f.write_str(SPACES)?;
                    padding -= SPACES.len();
                }
                f.write_str(SPACES.get(..padding).ok_or(fmt::Error)?)?;
                f.write_str("  ")?;
            }
            writeln!(f, "{}", row.help)?;
        }
        Ok(())
    })
}

/// The body of an `actions` reply. Validate the table with `check` first.
pub struct Listing<'a>(pub &'a [Binding]);

impl Binding {
    fn fields(&self) -> [&'static str; 3] {
        [self.chord.unwrap_or(""), self.arguments, self.help]
    }
}

impl Listing<'_> {
    /// Reserve a complete success before streaming the action table.
    pub fn append_ok(
        &self,
        admission: &dyn td_alloc::Reservations,
        out: &mut td_std::string::String,
        id: u64,
    ) -> super::Result<()> {
        let bytes = super::success_len(id, self.body_bytes()?)?;
        super::reply::append_line(admission, out, super::Success { id, body: self }, bytes)
    }

    /// Exact size before the frame encoder applies its ceiling.
    pub fn body_bytes(&self) -> super::Result<usize> {
        use super::Error::Limit;
        let mut total = self.0.len().checked_ilog10().unwrap_or(0) as usize + 1;
        for row in self.0 {
            total = total
                .checked_add(1)
                .and_then(|n| n.checked_add(row.name.len()))
                .ok_or(Limit)?;
            for field in row.fields() {
                let bytes = super::HexField::encoded_len(field.len())?;
                total = total
                    .checked_add(1)
                    .and_then(|n| n.checked_add(bytes))
                    .ok_or(Limit)?;
            }
        }
        Ok(total)
    }
}

impl fmt::Display for Listing<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.len())?;
        for row in self.0 {
            write!(f, "\t{}", row.name)?;
            for field in row.fields() {
                write!(f, "\t{}", super::HexField(field.as_bytes()))?;
            }
        }
        Ok(())
    }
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

    #[test]
    fn listing_size_matches_separator_and_field_encoding() {
        let row = Binding {
            name: "show",
            chord: Some("-"),
            arguments: "",
            help: "Show the current view with all its controls.",
        };
        let rows = [row; 100];
        for count in [0, 1, 9, 10, 99, 100] {
            let body = Listing(rows.get(..count).unwrap_or_default());
            assert_eq!(body.body_bytes(), Ok(body.to_string().len()));
        }
        let row = Binding {
            chord: Some("猫"),
            help: "x",
            ..row
        };
        assert_eq!(Listing(&[row]).to_string(), "1\tshow\te78cab\t-\t78");
        let absent = Binding { chord: None, ..row };
        assert_eq!(Listing(&[absent]).to_string(), "1\tshow\t-\t-\t78");
    }

    #[test]
    fn aligned_help_streams_to_the_supplied_writer() {
        let rows = [
            Binding {
                name: "go",
                chord: Some("→"),
                arguments: "",
                help: "Go.",
            },
            Binding {
                name: "next",
                chord: None,
                arguments: "N",
                help: "Skip.",
            },
        ];
        assert_eq!(help(&[]).to_string(), "");
        assert_eq!(
            help(&rows).to_string(),
            "go    →  -  Go.\nnext  -  N  Skip.\n"
        );
        struct Full;
        impl fmt::Write for Full {
            fn write_str(&mut self, _: &str) -> fmt::Result {
                Err(fmt::Error)
            }
        }
        assert!(fmt::write(&mut Full, format_args!("{}", help(&rows))).is_err());
    }

    #[test]
    fn help_handles_columns_wider_than_format_widths() {
        let row = Binding {
            name: "one",
            chord: None,
            arguments: "",
            help: "One.",
        };
        let wide = Binding {
            name: "two",
            arguments: core::str::from_utf8(&[b'x'; 65536]).unwrap_or_default(),
            ..row
        };
        let output = help(&[row, wide]).to_string();
        assert_eq!(
            output.lines().map(str::len).collect::<Vec<_>>(),
            [65550, 65550]
        );
    }
}
