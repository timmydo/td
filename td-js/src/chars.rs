//! Character classes of ECMA-262 §12 ("ECMAScript Language: Lexical
//! Grammar"). Identifiers are ASCII until td-unicode carries ID_Start and
//! ID_Continue (td-js/DESIGN.md, "Lexer"); the space separators are the
//! fixed set Unicode has held stable since 6.3.

/// ZWNJ and ZWJ, which IdentifierPartChar names beside ID_Continue
/// (§12.7).
pub const ZWNJ: char = '\u{200C}';
pub const ZWJ: char = '\u{200D}';

/// WhiteSpace (§12.2): TAB, VT, FF, ZWNBSP and every Zs code point.
pub fn is_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{FEFF}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{2000}'..='\u{200A}'
    )
}

/// LineTerminator (§12.3): LF, CR, LS and PS.
pub fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// IdentifierStartChar (§12.7) within ASCII.
pub fn is_ascii_id_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '$' || c == '_'
}

/// IdentifierPartChar (§12.7) within ASCII.
pub fn is_ascii_id_part(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '$' || c == '_'
}

/// A HexDigit's value (§12.9.3).
pub fn hex_value(c: char) -> Option<u32> {
    c.to_digit(16)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;

    // §12.2, Table 35 and USP: every Zs code point of Unicode 17.0.0.
    #[test]
    fn whitespace_is_the_spec_set() {
        let zs = [
            0x20, 0xA0, 0x1680, 0x2000, 0x2001, 0x2002, 0x2003, 0x2004, 0x2005, 0x2006, 0x2007,
            0x2008, 0x2009, 0x200A, 0x202F, 0x205F, 0x3000,
        ];
        for cp in zs.iter().chain([0x09, 0x0B, 0x0C, 0xFEFF].iter()) {
            let c = char::from_u32(*cp).unwrap_or('x');
            assert!(is_whitespace(c), "{cp:#x}");
        }
        // Not WhiteSpace: the line terminators, U+180E (Zs no longer),
        // ZWSP, NEL.
        for cp in [0x0A, 0x0D, 0x2028, 0x2029, 0x180E, 0x200B, 0x85, 0x200C] {
            let c = char::from_u32(cp).unwrap_or('x');
            assert!(!is_whitespace(c), "{cp:#x}");
        }
        // Exactly those 21, over every code point.
        let all = (0..=0x10FFFF).filter_map(char::from_u32);
        assert_eq!(all.clone().filter(|c| is_whitespace(*c)).count(), 21);
        assert_eq!(all.filter(|c| is_line_terminator(*c)).count(), 4);
    }

    // §12.3, Table 36.
    #[test]
    fn line_terminators_are_the_spec_set() {
        for c in ['\n', '\r', '\u{2028}', '\u{2029}'] {
            assert!(is_line_terminator(c));
        }
        for c in ['\u{85}', '\u{0B}', ' '] {
            assert!(!is_line_terminator(c));
        }
    }

    #[test]
    fn ascii_identifier_classes() {
        for c in ['a', 'Z', '$', '_'] {
            assert!(is_ascii_id_start(c) && is_ascii_id_part(c));
        }
        assert!(!is_ascii_id_start('0') && is_ascii_id_part('9'));
        for c in ['-', '#', '\\', '@', ZWNJ] {
            assert!(!is_ascii_id_start(c) && !is_ascii_id_part(c));
        }
    }
}
