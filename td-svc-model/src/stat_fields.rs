//! Borrowed /proc/<pid>/stat fields. Callers own validation and fallback policy.

#[derive(Debug, PartialEq, Eq)]
pub struct Record<'a> {
    pub prefix: Option<&'a [u8]>,
    pub name: Option<&'a [u8]>,
    pub tail: &'a [u8],
}

/// A command can contain whitespace, parentheses and non-UTF-8 bytes.
/// Readers of the tail alone need not interpret the prefix.
pub fn split(raw: &[u8]) -> Option<Record<'_>> {
    let close = raw.iter().rposition(|&b| b == b')')?;
    let head = raw.get(..close)?;
    let open = head.iter().position(|&b| b == b'(');
    Some(Record {
        prefix: open.and_then(|i| head.get(..i)),
        name: open.and_then(|i| head.get(i + 1..)),
        tail: raw.get(close + 1..)?,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub struct Fields<T> {
    pub state: Option<T>,
    pub parent: Option<T>,
    pub group: Option<T>,
    pub session: Option<T>,
    pub tty: Option<T>,
    pub user_ticks: Option<T>,
    pub system_ticks: Option<T>,
    pub threads: Option<T>,
    pub start_ticks: Option<T>,
    pub rss_pages: Option<T>,
}

/// Consume the columns after comm, keeping absent or malformed fields
/// independent. Each caller retains its own byte or text tokenization.
pub fn fields<T>(mut words: impl Iterator<Item = T>) -> Fields<T> {
    Fields {
        state: words.next(), // 3
        parent: words.next(),
        group: words.next(),
        session: words.next(),
        tty: words.next(),        // 7
        user_ticks: words.nth(6), // 14
        system_ticks: words.next(),
        threads: words.nth(4),     // 20
        start_ticks: words.nth(1), // 22
        rss_pages: words.nth(1),   // 24
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_bytes_cannot_shift_tail_columns() {
        let line = b"1 (a) (\xff\n) ) S 4 5 6 -7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24";
        let record = split(line);
        assert_eq!(
            record.as_ref().and_then(|r| r.prefix),
            Some(b"1 ".as_slice())
        );
        assert_eq!(
            record.as_ref().and_then(|r| r.name),
            Some(b"a) (\xff\n) ".as_slice())
        );
        let tail = record.and_then(|r| core::str::from_utf8(r.tail).ok());
        assert_eq!(
            tail.map(|t| fields(t.split_ascii_whitespace())),
            Some(Fields {
                state: Some("S"),
                parent: Some("4"),
                group: Some("5"),
                session: Some("6"),
                tty: Some("-7"),
                user_ticks: Some("14"),
                system_ticks: Some("15"),
                threads: Some("20"),
                start_ticks: Some("22"),
                rss_pages: Some("24"),
            })
        );
    }

    #[test]
    fn a_truncated_tail_retains_early_fields() {
        assert!(split(b"1 (unclosed").is_none());
        let row = fields("S 4 ?".split_ascii_whitespace());
        assert_eq!(row.parent, Some("4"));
        assert_eq!(row.group, Some("?"));
        assert_eq!(row.tty, None);
        assert_eq!(row.start_ticks, None);
    }
}
