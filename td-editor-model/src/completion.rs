//! Literal completion navigation over the caller's sorted paths.
use td_std::prelude::*;
pub const PAGE_ROWS: usize = 12;

pub struct Matches {
    paths: Vec<String>,
    selected: Option<usize>,
    skipped: usize,
}

impl Matches {
    pub fn new(paths: Vec<String>, skipped: usize) -> Self {
        Self {
            paths,
            selected: None,
            skipped,
        }
    }
    pub fn paths(&self) -> &[String] {
        &self.paths
    }
    pub fn skipped(&self) -> usize {
        self.skipped
    }
    pub fn selected(&self) -> Option<usize> {
        self.selected
    }
    /// Whether these could be completions of `text`, as a local scan's always
    /// are: a far side's replace what the person typed.
    pub fn complete(&self, text: &str) -> bool {
        !self.paths.is_empty() && self.paths.iter().all(|path| path.starts_with(text))
    }

    pub fn prefix(&self) -> &str {
        let Some(first) = self.paths.first() else {
            return "";
        };
        let mut end = first.len();
        for path in self.paths.iter().skip(1) {
            end = end.min(
                first
                    .bytes()
                    .zip(path.bytes())
                    .take_while(|(a, b)| a == b)
                    .count(),
            );
        }
        while !first.is_char_boundary(end) {
            end = end.saturating_sub(1);
        }
        first.get(..end).unwrap_or_default()
    }

    pub fn cycle(&mut self, backward: bool) -> Option<&str> {
        let count = self.paths.len();
        if count == 0 {
            return None;
        }
        let index = match self.selected {
            None if backward => count - 1,
            None => 0,
            Some(index) if backward => (index + count - 1) % count,
            Some(index) => (index + 1) % count,
        };
        self.selected = Some(index);
        self.paths.get(index).map(String::as_str)
    }

    pub fn descend(&self, text: &str) -> bool {
        self.paths.len() == 1 && text.ends_with('/')
    }

    pub fn page_by(&mut self, backward: bool, rows: usize) -> Option<&str> {
        let rows = rows.clamp(1, PAGE_ROWS);
        let last = self.paths.len().checked_sub(1)?;
        let current = self.selected.unwrap_or(0);
        let next = if backward {
            current.saturating_sub(rows)
        } else {
            current.saturating_add(rows).min(last)
        };
        self.selected = Some(next);
        self.paths.get(next).map(String::as_str)
    }

    pub fn count(&self) -> usize {
        self.paths.len()
    }

    pub fn page(&self, rows: usize) -> impl Iterator<Item = (usize, &str)> {
        let rows = rows.clamp(1, PAGE_ROWS);
        let start = self.selected.unwrap_or(0) / rows * rows;
        self.paths
            .iter()
            .enumerate()
            .skip(start)
            .take(rows)
            .map(|(n, p)| (n, p.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_multibyte_lists_keep_scalar_and_page_boundaries() {
        let mut list = Matches::new(Vec::new(), 0);
        assert_eq!(list.cycle(true), None);
        assert_eq!(list.page_by(false, 0), None);
        let mut list = Matches::new(vec!["αé".into(), "αê".into()], 1);
        assert_eq!(list.prefix(), "α");
        assert!(list.complete("α"));
        assert!(!list.complete("αé"));
        assert_eq!(list.cycle(true), Some("αê"));
        assert_eq!(list.page(0).next(), Some((1, "αê")));
        assert_eq!(list.cycle(false), Some("αé"));
    }
}
