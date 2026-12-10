//! Geometry of the UI's fixed hint face.

/// A glyph's columns and rows, and the advance from one to the next
/// (a column of space between).
pub const WIDTH: usize = 4;
pub const HEIGHT: usize = 5;
pub const ADVANCE: usize = 5;

/// The width of `text` in pixels: a glyph and a column of space each,
/// the last space left off; zero for nothing.
pub fn width(text: &str) -> usize {
    text.chars()
        .count()
        .saturating_mul(ADVANCE)
        .saturating_sub(ADVANCE - WIDTH)
}

#[cfg(test)]
mod tests {
    use super::width;

    #[test]
    fn width_leaves_off_the_last_space() {
        assert_eq!(width(""), 0);
        assert_eq!(width("F1"), 9);
        assert_eq!(width("Backspace"), 44);
    }
}
