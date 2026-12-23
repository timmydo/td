//! Fixed palettes, role mapping and bounded theme name parsing.
//! The caller owns persistence and supplies the file bytes.

pub use crate::font_search::{FileInfo, ReadError};
pub use td_draw::palette::{KEYS, ROLES};
use td_draw::{GlyphStyle, Primitive};
use td_std::{string::String, vec::Vec};

/// The chord that moves a window to the next theme. No consumer
/// and no editor key profile binds it, so the window keeps it; the editor
/// core's `F3` and `F7` and the consumers' `F2` and `F6` stay theirs.
pub const CHORD: &str = "F12";
/// The most bytes the file is read for: a name, a newline and room.
pub const MAX_FILE_BYTES: usize = 64;

/// File and directory names relative to the configuration home.
pub const FILE: &str = "theme";
pub const MAX_APP_ID: usize = 64;

/// A single plain program id owns the directory. The caller supplies
/// the two environment values, including any non-UTF-8 path bytes.
pub fn file_path_in(
    admission: &dyn td_alloc::Reservations,
    config_home: Option<&[u8]>,
    home: Option<&[u8]>,
    app_id: &str,
) -> Result<Option<Vec<u8>>, td_alloc::Error> {
    let plain = !app_id.is_empty()
        && app_id.len() <= MAX_APP_ID
        && !app_id.starts_with('.')
        && app_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !plain {
        return Ok(None);
    }
    crate::xdg::Base::Config.path_in(admission, config_home, home, &[app_id, FILE])
}

/// Emit the complete file directly to a caller's sink.
pub fn write_text<E>(theme: &Theme, mut write: impl FnMut(&str) -> Result<(), E>) -> Result<(), E> {
    write(theme.name)?;
    write("\n")
}

pub fn text_in(
    admission: &dyn td_alloc::Reservations,
    theme: &Theme,
) -> Result<String, td_alloc::Error> {
    let mut text = String::new();
    td_alloc::reserve_string_in(admission, &mut text, theme.name.len().saturating_add(1))?;
    write_text(theme, |part| {
        td_alloc::push_str_in(admission, &mut text, part)
    })?;
    Ok(text)
}

/// Owned file contents, empty on allocation refusal.
pub fn text(theme: &Theme) -> String {
    let admission = td_alloc::Alloc::UNLIMITED;
    text_in(&admission, theme).unwrap_or_default()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Theme {
    pub name: &'static str,
    /// The role colours in `KEYS` order.
    pub colors: [u32; ROLES],
}

/// The shared palette as it is: warm paper.
pub static SAND: Theme = Theme {
    name: "sand",
    colors: KEYS,
};
/// Cool blue-grey paper with a harbour-blue selection.
pub static HARBOR: Theme = Theme {
    name: "harbor",
    colors: [
        0xe4ebf0, 0x2c3a46, 0xd3dee6, 0x9aaebd, 0x2f638c, 0xbccbd6, 0x66798a, 0xa13a3a, 0xb6c8d5,
        0x66788b, 0x39693a, 0x7a5810, 0x66498a, 0xd6e6d6,
    ],
};
/// Pale green paper with a fern selection.
pub static MOSS: Theme = Theme {
    name: "moss",
    colors: [
        0xe7ecdc, 0x37402f, 0xd7dfc9, 0xa5b293, 0x4c6b37, 0xc3cdb2, 0x707a63, 0x973f33, 0xbfcaab,
        0x707a63, 0x3b6630, 0x785a14, 0x6b476b, 0xd3e0ea,
    ],
};
/// Blush paper with a plum selection.
pub static ROSE: Theme = Theme {
    name: "rose",
    colors: [
        0xf2e5e7, 0x47363c, 0xe6d4d8, 0xbc9fa6, 0x7a4560, 0xd4bfc4, 0x856c73, 0xa0302b, 0xd9c1c7,
        0x89727a, 0x42653a, 0x7f5713, 0x674b8b, 0xddd8ee,
    ],
};
/// Dark blue-slate ground with pale ink.
pub static DUSK: Theme = Theme {
    name: "dusk",
    colors: [
        0x1e2330, 0xd2d8e2, 0x2a3141, 0x4b5569, 0x8db2d8, 0x3a4457, 0x8590a4, 0xee8f80, 0x37425a,
        0x7f8aa0, 0x9cc78b, 0xdeb86b, 0xc79fd8, 0x233f40,
    ],
};
/// Dark warm-brown ground with an amber selection.
pub static EMBER: Theme = Theme {
    name: "ember",
    colors: [
        0x28221e, 0xe8ddcf, 0x352d27, 0x5e5148, 0xdba468, 0x4a3f36, 0x9a8b7a, 0xf08f7a, 0x4a3d33,
        0x948675, 0xabc98d, 0xe8c26c, 0xd6a3cb, 0x383f2a,
    ],
};

/// Every theme, in the order the chord moves through them; the first is
/// the default.
pub static THEMES: &[&Theme] = &[&SAND, &HARBOR, &MOSS, &ROSE, &DUSK, &EMBER];

impl Theme {
    pub fn prefers_dark(&self) -> bool {
        matches!(self.name, "dusk" | "ember")
    }

    /// `color` as this theme draws it: a palette colour becomes the
    /// theme's for its role, its top byte kept; any other passes through.
    pub fn map(&self, color: u32) -> u32 {
        let rgb = color & 0xff_ffff;
        KEYS.iter()
            .zip(self.colors)
            .find(|(key, _)| **key == rgb)
            .map_or(color, |(_, mapped)| mapped | (color & 0xff00_0000))
    }

    /// `primitive` with each of its colours mapped. A glyph's ink and
    /// background are mapped before the raster derives a fringe or blends
    /// coverage between them.
    pub fn primitive(&self, primitive: Primitive) -> Primitive {
        if self.colors == KEYS {
            return primitive;
        }
        match primitive {
            Primitive::Fill { rect, color } => Primitive::Fill {
                rect,
                color: self.map(color),
            },
            Primitive::Glyph {
                x,
                y,
                scalar,
                style,
            } => Primitive::Glyph {
                x,
                y,
                scalar,
                style: GlyphStyle {
                    ink: self.map(style.ink),
                    background: self.map(style.background),
                    ..style
                },
            },
            Primitive::Mark { x, y, scalar, ink } => Primitive::Mark {
                x,
                y,
                scalar,
                ink: self.map(ink),
            },
            // A picture's colours are its own.
            Primitive::Image { id, rect } => Primitive::Image { id, rect },
        }
    }

    /// The theme after this one in `THEMES`, the last followed by the
    /// first; a theme not in the list is followed by the first.
    pub fn next(&self) -> &'static Theme {
        let at = THEMES.iter().position(|theme| theme.name == self.name);
        at.and_then(|at| THEMES.get(at + 1))
            .or(THEMES.first())
            .copied()
            .unwrap_or(&SAND)
    }
}

/// The theme called `name`.
pub fn named(name: &str) -> Option<&'static Theme> {
    THEMES.iter().copied().find(|theme| theme.name == name)
}

/// The theme a file's bytes name: one name, surrounding ASCII whitespace
/// ignored, in at most `MAX_FILE_BYTES`.
pub fn parse(bytes: &[u8]) -> Option<&'static Theme> {
    if bytes.len() > MAX_FILE_BYTES {
        return None;
    }
    named(core::str::from_utf8(bytes).ok()?.trim_ascii())
}

/// A removed configuration file selects the default. A present file
/// must name a theme, even if its length changed after the open.
#[derive(Debug, PartialEq, Eq)]
pub enum LoadError<E> {
    File(ReadError<E>),
    Name,
}

pub fn load_file<F, E>(
    named: FileInfo,
    open: impl FnOnce() -> Result<Option<(F, FileInfo)>, E>,
    mut read: impl FnMut(&mut F, &mut [u8]) -> Result<usize, E>,
) -> Result<Option<&'static Theme>, LoadError<E>> {
    use LoadError::File;
    use ReadError::{Input, InvalidCount};
    named.checked(MAX_FILE_BYTES).map_err(File)?;
    let Some((mut file, opened)) = open().map_err(|e| File(Input(e)))? else {
        return Ok(None);
    };
    opened.checked(MAX_FILE_BYTES).map_err(File)?;
    let mut bytes = [0; MAX_FILE_BYTES + 1];
    let mut used = 0;
    while used < bytes.len() {
        let out = bytes.get_mut(used..).ok_or(File(InvalidCount))?;
        let count = read(&mut file, out).map_err(|e| File(Input(e)))?;
        if count == 0 {
            break;
        }
        if count > out.len() {
            return Err(File(InvalidCount));
        }
        used += count;
    }
    bytes
        .get(..used)
        .and_then(parse)
        .map(Some)
        .ok_or(LoadError::Name)
}

fn notice_in(admission: &dyn td_alloc::Reservations, context: &str, why: String) -> String {
    if why.is_empty() {
        return why;
    }
    let mut message = String::new();
    let size = context.len().saturating_add(2).saturating_add(why.len());
    if td_alloc::reserve_string_in(admission, &mut message, size).is_err() {
        return String::new();
    }
    td_alloc::write_fmt_in(admission, &mut message, format_args!("{context}: {why}"))
        .map(|()| message)
        .unwrap_or_default()
}

/// Keep the user's current choice even if it cannot be persisted.
/// A failed initial load still keeps the destination for the next change.
#[derive(Clone, Debug, Default)]
pub struct Choice<P> {
    theme: Option<&'static Theme>,
    path: Option<P>,
}
impl<P> Choice<P> {
    pub fn load_in(
        admission: &dyn td_alloc::Reservations,
        path: P,
        result: Result<Option<&'static Theme>, String>,
    ) -> (Self, Option<String>) {
        let (theme, notice) = match result {
            Ok(theme) => (theme, None),
            Err(why) => (None, Some(notice_in(admission, "theme", why))),
        };
        (
            Self {
                theme,
                path: Some(path),
            },
            notice,
        )
    }
    pub fn current(&self) -> &'static Theme {
        self.theme.unwrap_or(&SAND)
    }
    pub fn advance_in(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        save: impl FnOnce(&P, &'static Theme) -> Result<(), String>,
    ) -> Result<(), String> {
        let next = self.current().next();
        self.theme = Some(next);
        if let Some(path) = &self.path {
            save(path, next).map_err(|why| notice_in(admission, "theme not kept", why))?;
        }
        Ok(())
    }
}

/// The host supplies the directory and basename as Unix bytes.
pub fn sibling_in(
    admission: &dyn td_alloc::Reservations,
    root: &[u8],
    name: &[u8],
) -> Result<Vec<u8>, td_alloc::Error> {
    let separator = if root.is_empty() || root.ends_with(b"/") {
        b"".as_slice()
    } else {
        b"/".as_slice()
    };
    let parts = [root, separator, name, b".new"];
    let size = parts
        .iter()
        .fold(0usize, |len, part| len.saturating_add(part.len()));
    let mut bytes = td_alloc::with_capacity_in(admission, size)?;
    for part in parts {
        td_alloc::extend_from_slice_in(admission, &mut bytes, part)?;
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_file_read_distinguishes_missing_replaced_and_grown_files() {
        let good = FileInfo {
            regular: true,
            length: 4,
        };
        let pipe = FileInfo {
            regular: false,
            ..good
        };
        let read = |_: &mut (), _: &mut [u8]| Err::<usize, _>(());
        assert_eq!(load_file(good, || Ok(None), read), Ok(None));
        assert_eq!(
            load_file(pipe, || Err(()), read),
            Err(LoadError::File(ReadError::NotRegular))
        );
        assert_eq!(
            load_file(good, || Ok(Some(((), pipe))), read),
            Err(LoadError::File(ReadError::NotRegular))
        );
        let run = |len| {
            let mut input = b"moss"
                .iter()
                .copied()
                .chain(core::iter::repeat(b' '))
                .take(len);
            let result = load_file(
                good,
                || Ok::<_, ()>(Some(((), good))),
                |_, out| match (out.first_mut(), input.next()) {
                    (Some(first), Some(b)) => {
                        *first = b;
                        Ok(1)
                    }
                    _ => Ok(0),
                },
            );
            (result, input.count())
        };
        assert_eq!(run(MAX_FILE_BYTES), (Ok(Some(&MOSS)), 0));
        assert_eq!(run(MAX_FILE_BYTES + 2), (Err(LoadError::Name), 1));
    }
    use td_alloc::Alloc;

    #[test]
    fn refused_storage_does_not_fund_another_diagnostic() -> Result<(), td_alloc::Error> {
        let one = Alloc::new(1);
        assert!(notice_in(&one, "theme not kept", String::new()).is_empty());
        td_alloc::Reservations::admit_allocation(&one)
    }

    #[test]
    fn failed_storage_keeps_the_selected_theme_and_destination() -> Result<(), String> {
        for (attempts, policy) in [
            Alloc::new(0),
            Alloc::new(1),
            Alloc::new(2),
            Alloc::UNLIMITED,
        ]
        .into_iter()
        .enumerate()
        {
            let (mut choice, notice) = Choice::load_in(&policy, 7, Err("bad".into()));
            assert_eq!(choice.current(), &SAND);
            assert_eq!(
                notice.as_deref(),
                Some(if attempts < 1 { "" } else { "theme: bad" })
            );
            let mut called = false;
            let result = choice.advance_in(&policy, |path, next| {
                called = true;
                assert_eq!(*path, 7);
                assert_eq!(next, SAND.next());
                Err("full".into())
            });
            assert!(called);
            assert_eq!(
                result.as_ref().map_err(String::as_str),
                Err(if attempts < 2 {
                    ""
                } else {
                    "theme not kept: full"
                })
            );
            assert_eq!(choice.current(), SAND.next());
            choice.advance_in(&policy, |path, next| {
                assert_eq!((*path, next), (7, SAND.next().next()));
                Ok(())
            })?;
        }
        let mut local = Choice::<u32>::default();
        local.advance_in(&Alloc::new(0), |_, _| Err("unexpected save".into()))?;
        assert_eq!(local.current(), SAND.next());
        Ok(())
    }

    #[test]
    fn sibling_preserves_raw_bytes_and_admits_before_copy() -> Result<(), td_alloc::Error> {
        assert!(sibling_in(&Alloc::new(0), b"/home/", b"\xff").is_err());
        for policy in [Alloc::new(1), Alloc::UNLIMITED] {
            let path = sibling_in(&policy, b"/home/", b"\xff");
            assert_eq!(path?, b"/home/\xff.new");
        }
        Ok(())
    }

    #[test]
    fn theme_paths_validate_before_admission_and_preserve_bytes() -> Result<(), td_alloc::Error> {
        let none = Alloc::new(0);
        let home = Some(b"/home/\xff/".as_slice());
        assert_eq!(file_path_in(&none, None, home, "../td")?, None);
        assert!(file_path_in(&none, None, home, "td-app").is_err());
        let path = file_path_in(&Alloc::new(1), Some(b"relative"), home, "td-app")?;
        assert_eq!(
            path.as_deref(),
            Some(b"/home/\xff/.config/td-app/theme".as_slice())
        );
        Ok(())
    }

    #[test]
    fn write_failures_stop_at_the_first_refused_piece() -> Result<(), td_alloc::Error> {
        let mut calls = 0;
        let result = write_text(&SAND, |part| {
            calls += 1;
            Err(part.len())
        });
        assert_eq!((result, calls), (Err(4), 1));
        for &theme in THEMES {
            assert!(text_in(&Alloc::new(0), theme).is_err());
            let line = text_in(&Alloc::new(1), theme)?;
            assert_eq!(line.strip_suffix('\n'), Some(theme.name));
            assert_eq!(parse(line.as_bytes()), Some(theme));
        }
        Ok(())
    }
}
