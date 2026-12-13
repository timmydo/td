//! Greedy word wrap for the cell grid: text broken at whitespace into
//! rows of at most a given number of characters.

use td_std::{string::String, vec::Vec};

/// `text` broken at whitespace into rows of at most `columns` characters,
/// a run of whitespace read as one space and a word longer than a row
/// split across rows. Empty text is one empty row; no columns is the
/// whole text as one row, where splitting could never fit.
pub fn wrap(text: &str, columns: usize) -> Vec<String> {
    td_draw::cells::wrap(text, columns)
        .map(|row| row.collect())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_fill_rows_and_whitespace_runs_are_one_space() {
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("one two three", 13), ["one two three"]);
        assert_eq!(wrap("  one \t two\n", 20), ["one two"]);
        assert_eq!(wrap("a b", 1), ["a", "b"]);
    }

    #[test]
    fn a_long_word_splits_and_its_tail_takes_the_next_word() {
        assert_eq!(wrap("abcdefgh ij", 3), ["abc", "def", "gh", "ij"]);
        assert_eq!(wrap("x abcdef y", 3), ["x", "abc", "def", "y"]);
        assert_eq!(wrap("abcd e", 3), ["abc", "d e"]);
    }

    #[test]
    fn width_counts_characters_not_bytes() {
        assert_eq!(wrap("ééé ü", 5), ["ééé ü"]);
        assert_eq!(wrap("éééé", 2), ["éé", "éé"]);
    }

    #[test]
    fn empty_text_is_one_empty_row_and_no_columns_is_one_row() {
        assert_eq!(wrap("", 10), [""]);
        assert_eq!(wrap("   ", 10), [""]);
        assert_eq!(wrap("one two", 0), ["one two"]);
    }

    /// td-pass's prompt case, which this wrap was lifted from.
    #[test]
    fn a_prompt_keeps_every_word_whole_within_its_columns() {
        let text = "create a portable vault: enroll the separate backup key";
        let rows = wrap(text, 20);
        assert_eq!(
            rows,
            [
                "create a portable",
                "vault: enroll the",
                "separate backup key"
            ]
        );
        assert_eq!(rows.join(" "), text);
        assert_eq!(wrap("0123456789ab cd", 5), ["01234", "56789", "ab cd"]);
        assert_eq!(wrap("exactly five", 5), ["exact", "ly", "five"]);
        assert_eq!(wrap("é é é", 3), ["é é", "é"]);
    }

    #[test]
    fn no_row_is_wider_than_the_columns() {
        let text = "the quick brown fox jumps over a lazy dog supercalifragilistic";
        for columns in 1..=20 {
            assert!(wrap(text, columns)
                .iter()
                .all(|row| row.chars().count() <= columns));
        }
    }
}
