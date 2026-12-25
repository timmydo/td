//! The characters that show nothing or change the direction of what is
//! around them. Mounted alone by `#[path]` where Cargo cannot reach it.

/// Whether a reader cannot see `c`: Unicode 17's default-ignorable
/// characters, which hold the zero-width, directional, joining, variation
/// and tag characters, and what else draws nothing: line and paragraph
/// separators, interlinear annotation, hieroglyph joiners and the empty
/// braille cell. Controls (`char::is_control`) and characters that show as
/// a space are the caller's to judge.
pub const fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fffb}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}
