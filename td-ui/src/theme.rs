//! The colour themes a raster paints in: six fixed palettes over the roles
//! the shared palette names (`raster`'s constants and status inks, and the
//! panel's selected row and disabled ink), each giving every one of those
//! colours its own; the chord a window cycles them with; and the
//! path and text of the file a program's choice is kept in. A colour that
//! is not one of the palette's passes through, so a document's or a
//! chart's own colours are left as they are. `theme_file` reads and writes
//! the file; nothing here touches the environment or the filesystem.

use std::ffi::OsStr;
use std::path::PathBuf;

pub use td_widgets::theme::*;

/// The file a program's theme is kept in, under its own directory in the
/// configuration home.
pub const FILE: &str = "theme";
/// The longest program id a path is built for.
pub const MAX_APP_ID: usize = 64;

/// What the file holds for `theme`.
pub fn text(theme: &Theme) -> String {
    format!("{}\n", theme.name)
}

/// Where program `app_id` keeps its theme, given `XDG_CONFIG_HOME` and
/// `HOME`: `FILE` in the program's directory under the configuration home
/// (`XDG_CONFIG_HOME`, else `HOME/.config`), beside the `config.toml`
/// td-news and td-mail read. A relative or empty value is ignored, as the
/// XDG base directory specification says. An id that is not one plain
/// name of at most `MAX_APP_ID` ASCII letters, digits, `-`, `_` and `.`,
/// not beginning with `.`, has no file.
pub fn path(config_home: Option<&OsStr>, home: Option<&OsStr>, app_id: &str) -> Option<PathBuf> {
    let plain = !app_id.is_empty()
        && app_id.len() <= MAX_APP_ID
        && !app_id.starts_with('.')
        && app_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !plain {
        return None;
    }
    let base = crate::xdg::dir(crate::xdg::Base::Config, config_home, home)?;
    Some(base.join(app_id).join(FILE))
}

#[cfg(test)]
#[allow(clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use td_draw::palette::{CHROME, DISABLED, INK, PAPER, SELECTED_ROW};
    use td_draw::{GlyphStyle, Primitive};

    /// WCAG 2 contrast between two colours, times 100.
    fn contrast(a: u32, b: u32) -> u32 {
        fn linear(channel: u32) -> f64 {
            let c = f64::from(channel & 255) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        let luminance = |color: u32| {
            0.2126 * linear(color >> 16) + 0.7152 * linear(color >> 8) + 0.0722 * linear(color)
        };
        let (a, b) = (luminance(a), luminance(b));
        ((a.max(b) + 0.05) / (a.min(b) + 0.05) * 100.0) as u32
    }

    #[test]
    fn every_theme_keeps_the_pairs_the_widgets_draw_legible() {
        // (foreground role, ground role, least contrast x100), each at or
        // under the default's own: body text, menu text, a panel's
        // selected row, an unfocused selection, selected text on its band,
        // line numbers, a disabled entry and button, borders, the status
        // inks, which also band paper-ink rows, and the message list's
        // tone inks on chrome and on a selected row, a status row's
        // warning on chrome among them; and on the person's
        // own bubble, ink, line numbers, the tone inks and the border a
        // lit icon is.
        let pairs = [
            (1, 0, 700),
            (1, 2, 600),
            (1, 8, 500),
            (1, 5, 500),
            (0, 4, 450),
            (6, 0, 300),
            (6, 2, 280),
            (9, 2, 280),
            (3, 0, 160),
            (3, 2, 140),
            (7, 0, 450),
            (10, 0, 450),
            (11, 0, 450),
            (12, 0, 450),
            (9, 0, 340),
            (9, 8, 230),
            (4, 2, 400),
            (4, 8, 310),
            (7, 2, 390),
            (11, 2, 390),
            (7, 8, 300),
            (6, 8, 230),
            (1, 13, 600),
            (6, 13, 280),
            (4, 13, 390),
            (7, 13, 390),
            (10, 13, 390),
            (11, 13, 390),
            (12, 13, 390),
            (3, 13, 140),
        ];
        for theme in THEMES {
            for (fore, ground, least) in pairs {
                let got = contrast(theme.colors[fore], theme.colors[ground]);
                assert!(
                    got >= least,
                    "{}: role {fore} on role {ground} is {got}",
                    theme.name
                );
            }
        }
    }

    #[test]
    fn sand_is_the_shared_palette_and_the_roles_are_distinct() {
        for key in KEYS {
            assert_eq!(SAND.map(key), key);
            assert_eq!(key & 0xff00_0000, 0);
        }
        for (at, key) in KEYS.iter().enumerate() {
            assert!(!KEYS[at + 1..].contains(key), "role colour {key:06x} twice");
        }
    }

    #[test]
    fn a_theme_maps_palette_colours_keeps_their_top_byte_and_passes_others() {
        assert_eq!(DUSK.map(PAPER), 0x1e2330);
        assert_eq!(DUSK.map(INK), 0xd2d8e2);
        assert_eq!(DUSK.map(SELECTED_ROW), 0xff37_425a);
        assert_eq!(DUSK.map(DISABLED), 0xff7f_8aa0);
        assert_eq!(DUSK.map(0x0033aa), 0x0033aa);
        assert_eq!(DUSK.map(0xff00_0000), 0xff00_0000);
        let style = GlyphStyle::medium(INK, CHROME);
        let Primitive::Glyph { style: mapped, .. } = HARBOR.primitive(Primitive::Glyph {
            x: 1,
            y: 2,
            scalar: 'a',
            style,
        }) else {
            panic!("a glyph stays a glyph");
        };
        assert_eq!(mapped, GlyphStyle::medium(0x2c3a46, 0xd3dee6));
    }

    #[test]
    fn the_chord_visits_every_theme_once_and_returns() {
        let mut theme = &SAND;
        let mut seen = Vec::new();
        for _ in 0..THEMES.len() {
            seen.push(theme.name);
            theme = theme.next();
        }
        assert_eq!(theme.name, "sand");
        assert_eq!(seen, ["sand", "harbor", "moss", "rose", "dusk", "ember"]);
        let stranger = Theme {
            name: "stranger",
            colors: KEYS,
        };
        assert_eq!(stranger.next().name, "sand");
    }

    #[test]
    fn the_file_names_one_theme() {
        for theme in THEMES {
            assert_eq!(parse(text(theme).as_bytes()), Some(theme));
            assert_eq!(named(theme.name), Some(theme));
        }
        assert_eq!(parse(b"  moss\r\n"), Some(&MOSS));
        for refused in [
            &b""[..],
            b"Moss",
            b"moss dusk",
            b"\xff",
            &[b' '; MAX_FILE_BYTES + 1],
        ] {
            assert_eq!(parse(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn the_path_is_the_programs_own_under_the_configuration_home() {
        let os = |text: &'static str| Some(OsStr::new(text));
        assert_eq!(
            path(os("/c"), os("/h"), "td-news"),
            Some(PathBuf::from("/c/td-news/theme"))
        );
        assert_eq!(
            path(None, os("/h"), "td-mail"),
            Some(PathBuf::from("/h/.config/td-mail/theme"))
        );
        assert_eq!(
            path(os("relative"), os("/h"), "td-mail"),
            Some(PathBuf::from("/h/.config/td-mail/theme"))
        );
        assert_eq!(
            path(os(""), os("/h"), "td-mail"),
            Some(PathBuf::from("/h/.config/td-mail/theme"))
        );
        assert_eq!(path(None, os("h"), "td-mail"), None);
        assert_eq!(path(None, None, "td-mail"), None);
        let long = "a".repeat(MAX_APP_ID + 1);
        for refused in ["", ".", "..", ".hidden", "a/b", "a b", "é", long.as_str()] {
            assert_eq!(path(os("/c"), None, refused), None, "{refused:?}");
        }
        assert!(path(os("/c"), None, &long[1..]).is_some());
    }
}
