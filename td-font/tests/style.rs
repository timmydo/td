use td_font::style::Style::{self, Bold, BoldItalic, Italic, Regular};

#[test]
fn requested_styles_resolve_against_each_available_family() {
    for bold in [false, true] {
        for italic in [false, true] {
            for both in [false, true] {
                let has = |style| match style {
                    Bold => bold,
                    Italic => italic,
                    BoldItalic => both,
                    Regular => true,
                };
                let b = if bold { Bold } else { Regular };
                let i = if italic { Italic } else { Regular };
                let bi = if both {
                    BoldItalic
                } else if italic {
                    Italic
                } else {
                    b
                };
                for (weight, slant, expected) in [
                    (false, false, Regular),
                    (true, false, b),
                    (false, true, i),
                    (true, true, bi),
                ] {
                    assert_eq!(Style::from_flags(weight, slant).resolve(has), expected);
                }
            }
        }
    }
}
