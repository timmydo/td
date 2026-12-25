//! Text split where a reader must be told of a character they cannot see.
use crate::invisible::is_invisible;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part<'a> {
    /// Shows as itself. Controls are the caller's to judge.
    Text(&'a str),
    /// To be marked: nothing on the screen gives it away.
    Hidden(char),
}

/// The parts of `text` in order. A joiner or variation selector stays in
/// the text only where writing needs it and it follows what it works on:
/// inside an emoji, after an Indic virama, between two Arabic letters.
pub fn parts(text: &str) -> Parts<'_> {
    Parts {
        rest: text,
        before: '\0',
    }
}

#[derive(Clone, Debug)]
pub struct Parts<'a> {
    rest: &'a str,
    /// The character `rest` follows, or NUL after a hidden one.
    before: char,
}

impl<'a> Iterator for Parts<'a> {
    type Item = Part<'a>;

    fn next(&mut self) -> Option<Part<'a>> {
        let mut at = 0;
        while let Some(tail) = self.rest.get(at..) {
            let Some(c) = tail.chars().next() else { break };
            if is_invisible(c) {
                let kept = kept(self.before, c, tail);
                if kept == 0 {
                    if at > 0 {
                        break;
                    }
                    self.rest = tail.get(c.len_utf8()..).unwrap_or_default();
                    self.before = '\0';
                    return Some(Part::Hidden(c));
                }
                at += kept;
            } else {
                at += c.len_utf8();
            }
            self.before = c;
        }
        let (text, rest) = self.rest.split_at_checked(at)?;
        self.rest = rest;
        (!text.is_empty()).then_some(Part::Text(text))
    }
}

/// The emoji flags spelled with tag characters, after their black flag.
const FLAGS: &[&str] = &[
    "\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}",
    "\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}",
    "\u{e0067}\u{e0062}\u{e0077}\u{e006c}\u{e0073}\u{e007f}",
];

/// How many bytes of `tail`, which starts with the invisible `c`, stay
/// unmarked after `before`.
fn kept(before: char, c: char, tail: &str) -> usize {
    let after = tail.chars().nth(1).unwrap_or('\0');
    let stays = match c {
        '\u{fe0e}' => is_emoji(before),
        '\u{fe0f}' => {
            is_emoji(before) || (matches!(before, '0'..='9' | '#' | '*') && after == '\u{20e3}')
        }
        '\u{200d}' => {
            is_virama(before) || (is_emoji(after) && (is_emoji(before) || before == '\u{fe0f}'))
        }
        '\u{200c}' => is_virama(before) || (is_arabic(before) && is_arabic(after)),
        _ if before == '\u{1f3f4}' => {
            let flag = FLAGS.iter().find(|flag| tail.starts_with(**flag));
            return flag.map_or(0, |flag| flag.len());
        }
        _ => false,
    };
    if stays {
        c.len_utf8()
    } else {
        0
    }
}

/// The blocks emoji are in, and the few outside them. All of it shows.
const fn is_emoji(c: char) -> bool {
    matches!(
        c,
        '\u{a9}'
            | '\u{ae}'
            | '\u{203c}'
            | '\u{2049}'
            | '\u{2122}'
            | '\u{2139}'
            | '\u{2190}'..='\u{21ff}'
            | '\u{2300}'..='\u{23ff}'
            | '\u{24c2}'
            | '\u{25a0}'..='\u{27bf}'
            | '\u{2900}'..='\u{297f}'
            | '\u{2b00}'..='\u{2bff}'
            | '\u{3030}'
            | '\u{303d}'
            | '\u{3297}'
            | '\u{3299}'
            | '\u{1f000}'..='\u{1faff}'
    )
}

/// The sign that suppresses a vowel in the scripts of India and Sri Lanka,
/// after which a joiner chooses the shape of the letters.
const fn is_virama(c: char) -> bool {
    matches!(
        c,
        '\u{94d}'
            | '\u{9cd}'
            | '\u{a4d}'
            | '\u{acd}'
            | '\u{b4d}'
            | '\u{bcd}'
            | '\u{c4d}'
            | '\u{ccd}'
            | '\u{d4d}'
            | '\u{dca}'
    )
}

const fn is_arabic(c: char) -> bool {
    matches!(c, '\u{620}'..='\u{6ff}' | '\u{750}'..='\u{77f}' | '\u{8a0}'..='\u{8ff}')
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn marked(text: &str) -> String {
        parts(text)
            .map(|part| match part {
                Part::Text(text) => text.to_string(),
                Part::Hidden(c) => format!("[{:X}]", u32::from(c)),
            })
            .collect()
    }

    #[test]
    fn what_shows_nothing_is_hidden_and_the_rest_is_kept_whole() {
        for (text, want) in [
            ("", ""),
            ("plain \u{a0}text\t\n", "plain \u{a0}text\t\n"),
            ("a\u{200b}b", "a[200B]b"),
            ("\u{feff}\u{2060}x\u{ad}", "[FEFF][2060]x[AD]"),
            ("a\u{202e}b\u{2069}", "a[202E]b[2069]"),
            ("a\u{e0041}\u{e007f}", "a[E0041][E007F]"),
            ("a\u{fe0f}b\u{e0100}", "a[FE0F]b[E0100]"),
            // Combining marks show, in any script.
            ("e\u{301}\u{327} שָׁ ก็ มี่", "e\u{301}\u{327} שָׁ ก็ มี่"),
        ] {
            assert_eq!(marked(text), want, "{text:?}");
        }
        let text = "a\u{200b}b";
        let all: Vec<_> = parts(text).collect();
        assert_eq!(
            all,
            [Part::Text("a"), Part::Hidden('\u{200b}'), Part::Text("b")]
        );
    }

    #[test]
    fn joiners_stay_only_where_writing_needs_them() {
        for kept in [
            "👩\u{200d}💻 👩🏽\u{200d}🚀 ❤\u{fe0f}\u{200d}🔥 🏳\u{fe0f}\u{200d}🌈",
            "1\u{fe0f}\u{20e3} #\u{fe0f}\u{20e3} ☺\u{fe0e} ©\u{fe0f}",
            "🏴\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}!",
            "क\u{94d}\u{200d}ष ක\u{dca}\u{200d}ර ക\u{d4d}\u{200d}",
            "می\u{200c}خواهم",
            "ക\u{d4d}\u{200d}→ क\u{94d}\u{200d}©",
        ] {
            assert_eq!(marked(kept), kept);
        }
        for (text, want) in [
            ("a\u{200d}b\u{200c}c", "a[200D]b[200C]c"),
            ("👩\u{200d}x", "👩[200D]x"),
            ("👩\u{200d}\u{200d}💻", "👩[200D][200D]💻"),
            ("👩\u{200b}\u{200d}💻", "👩[200B][200D]💻"),
            ("☺\u{fe0f}\u{fe0f}", "☺\u{fe0f}[FE0F]"),
            ("1\u{fe0f}2", "1[FE0F]2"),
            ("क\u{94d}\u{200d}\u{200c}", "क\u{94d}\u{200d}[200C]"),
            ("ب\u{200c} \u{200c}ب", "ب[200C] [200C]ب"),
            ("ب\u{200d}ب", "ب[200D]ب"),
            ("🏴\u{e0067}\u{e0062}x", "🏴[E0067][E0062]x"),
            (
                "🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}\u{e0041}",
                "🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}[E0041]",
            ),
        ] {
            assert_eq!(marked(text), want, "{text:?}");
        }
    }
}
