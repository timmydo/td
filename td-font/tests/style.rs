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

#[test]
fn glyph_lookup_stops_at_the_first_accepted_candidate() {
    let candidates = [(Italic, 'x'), (Regular, 'x'), (Italic, '?'), (Regular, '?')];
    for accepted in 0..=candidates.len() {
        let mut tried = Vec::new();
        let hit = Italic.find_glyph('x', Some('?'), |style, scalar| {
            tried.push((style, scalar));
            (tried.len() == accepted + 1).then_some(0)
        });
        assert!(tried
            .into_iter()
            .eq(candidates.into_iter().take(accepted + 1)));
        assert_eq!(hit, (accepted < candidates.len()).then_some(0));
    }
    let mut tried = Vec::new();
    let hit = Regular.find_glyph('x', None, |style, scalar| {
        tried.push((style, scalar));
        None::<()>
    });
    assert_eq!(hit, None);
    assert_eq!(tried, [(Regular, 'x')]);
}
