//! Terminal-independent task names, attachment controls and VT redraw.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod redraw;
pub use redraw::{draw, BLANK, ENTER, LEAVE};

/// A task is a single ordinary filename and safe to print in a listing.
pub fn task(name: &str) -> bool {
    name.len() <= 32
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

pub const MAX_ROWS: u16 = 160;
pub const MAX_COLUMNS: u16 = 400;
pub const MAX_CELLS: usize = MAX_ROWS as usize * MAX_COLUMNS as usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grid {
    pub rows: u16,
    pub columns: u16,
}

impl Grid {
    pub fn new(rows: u16, columns: u16) -> Self {
        Self {
            rows: if rows == 0 { 24 } else { rows.min(MAX_ROWS) },
            columns: if columns == 0 {
                80
            } else {
                columns.min(MAX_COLUMNS)
            },
        }
    }

    pub fn encode(self) -> [u8; 4] {
        let [a, b] = self.rows.to_be_bytes();
        let [c, d] = self.columns.to_be_bytes();
        [a, b, c, d]
    }

    pub fn decode([a, b, c, d]: [u8; 4]) -> Option<Self> {
        let raw = Self {
            rows: u16::from_be_bytes([a, b]),
            columns: u16::from_be_bytes([c, d]),
        };
        (Self::new(raw.rows, raw.columns) == raw).then_some(raw)
    }

    pub fn dimensions(self) -> (usize, usize) {
        (usize::from(self.rows), usize::from(self.columns))
    }
}

const PREFIX: u8 = 0x1d; // Ctrl-]

#[derive(Default)]
pub struct Keys {
    prefix: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Action<'a> {
    Send(&'a [u8]),
    Redraw,
    Older,
    Newer,
}

impl Keys {
    /// False detaches. A prefix, including a quoted prefix, may straddle reads.
    pub fn handle<E>(
        &mut self,
        mut bytes: &[u8],
        mut emit: impl FnMut(Action<'_>) -> Result<(), E>,
    ) -> Result<bool, E> {
        while let Some((&head, tail)) = bytes.split_first() {
            if self.prefix {
                self.prefix = false;
                match head {
                    b'd' => return Ok(false),
                    b'r' => emit(Action::Redraw)?,
                    b'u' => emit(Action::Older)?,
                    b'n' => emit(Action::Newer)?,
                    PREFIX => emit(Action::Send(&[PREFIX]))?,
                    other => emit(Action::Send(&[PREFIX, other]))?,
                }
                bytes = tail;
            } else if head == PREFIX {
                self.prefix = true;
                bytes = tail;
            } else {
                let n = bytes
                    .iter()
                    .position(|&b| b == PREFIX)
                    .unwrap_or(bytes.len());
                let Some((data, rest)) = bytes.split_at_checked(n) else {
                    break;
                };
                emit(Action::Send(data))?;
                bytes = rest;
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn safe_component_and_wire_size() {
        for bad in [
            "",
            ".",
            "..",
            "-x",
            "/foo",
            "a/b",
            "a\nb",
            "ß",
            &"a".repeat(33),
        ] {
            assert!(!task(bad));
        }
        assert!(task("A.12_issue-3"));
        let grid = Grid::new(0, u16::MAX);
        assert_eq!(grid.dimensions(), (24, MAX_COLUMNS as usize));
        assert_eq!(Grid::decode(grid.encode()), Some(grid));
        assert!(Grid::decode([255; 4]).is_none());
        assert!(Grid::decode([0; 4]).is_none());
    }

    #[test]
    fn split_prefix_quotes_and_detaches() {
        let mut keys = Keys::default();
        let mut bytes = Vec::new();
        let mut commands = String::new();
        let mut dispatch = |a: Action<'_>| {
            match a {
                Action::Send(data) => bytes.extend_from_slice(data),
                Action::Redraw => commands.push('r'),
                Action::Older => commands.push('u'),
                Action::Newer => commands.push('n'),
            }
            Ok::<_, ()>(())
        };
        assert!(keys.handle(b"\x03x\x1d", &mut dispatch).unwrap());
        assert!(keys
            .handle(b"u\x1dr\x1dn\x1d\x1d\x1dz", &mut dispatch)
            .unwrap());
        assert!(!keys.handle(b"\x1ddno", &mut dispatch).unwrap());
        assert_eq!(bytes, b"\x03x\x1d\x1dz");
        assert_eq!(commands, "urn");
    }
}
