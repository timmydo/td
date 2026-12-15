//! Two-line pages of escaped path bytes for the marked-file review.
use core::fmt;
use td_alloc::SmallText;

#[derive(Default)]
pub struct Page {
    pub total: usize,
    rows: [SmallText<64>; 2],
}

impl Page {
    /// Count every line, keeping only the requested page.
    pub fn scan<'a>(paths: impl Iterator<Item = &'a [u8]>, columns: usize, page: usize) -> Self {
        let mut out = Self::default();
        let start = page.saturating_mul(2);
        let width = columns.clamp(1, 64);
        for (index, path) in paths.enumerate() {
            // A usize in decimal, a colon and a space.
            let mut prefix = [0u8; 24];
            let ordinal =
                td_alloc::format_into(&mut prefix, format_args!("{}: ", index.saturating_add(1)))
                    .unwrap_or_default();
            let escaped = path.iter().copied().flat_map(core::ascii::escape_default);
            for (offset, byte) in ordinal.bytes().chain(escaped).enumerate() {
                if offset % width == 0 {
                    out.total = out.total.saturating_add(1);
                }
                if let Some(row) = (out.total - 1)
                    .checked_sub(start)
                    .and_then(|i| out.rows.get_mut(i))
                {
                    // The prefix and escape_default are ASCII and the row is at most 64 bytes.
                    let _ = row.try_push_str(char::from(byte).encode_utf8(&mut [0; 4]));
                }
            }
        }
        out
    }

    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.rows
            .iter()
            .map(SmallText::as_str)
            .filter(|s| !s.is_empty())
    }

    pub fn last(&self) -> usize {
        self.total.saturating_sub(1) / 2
    }
}

impl fmt::Display for Page {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, line) in self.lines().enumerate() {
            if index != 0 {
                f.write_str("\n")?;
            }
            f.write_str(line)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_std::prelude::*;

    #[test]
    fn pages_preserve_raw_bytes_and_start_each_path_on_a_new_line() {
        let paths = [b"x\xff".as_slice(), b"a\nb"];
        let first = Page::scan(paths.into_iter(), 4, 0);
        assert_eq!(first.total, 4);
        assert_eq!(first.to_string(), "1: x\n\\xff");
        assert_eq!(
            Page::scan(paths.into_iter(), 4, 1).to_string(),
            "2: a\n\\nb"
        );
        assert_eq!(
            Page::scan(paths.into_iter(), 4, usize::MAX).lines().count(),
            0
        );
    }
}
