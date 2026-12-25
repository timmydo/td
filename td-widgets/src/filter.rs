//! The bounded ASCII query shared by td's launcher and portal lists.

pub const MAX_QUERY_BYTES: usize = 64;

/// A single launcher's or finder's ASCII filter, stored inline.
#[derive(Clone)]
pub struct Query {
    bytes: [u8; MAX_QUERY_BYTES],
    len: usize,
}

impl core::fmt::Debug for Query {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.as_str().fmt(f)
    }
}

impl Default for Query {
    fn default() -> Self {
        Self {
            bytes: [0; MAX_QUERY_BYTES],
            len: 0,
        }
    }
}

/// Add one character using the shared ASCII input policy.
pub fn insert(query: &mut Query, character: char) -> bool {
    if !character.is_ascii() || character.is_ascii_control() {
        return false;
    }
    let Some(slot) = query.bytes.get_mut(query.len) else {
        return false;
    };
    *slot = character.to_ascii_lowercase() as u8;
    query.len += 1;
    true
}

impl Query {
    pub fn backspace(&mut self) -> bool {
        let Some(len) = self.len.checked_sub(1) else {
            return false;
        };
        self.len = len;
        true
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }

    pub fn as_str(&self) -> &str {
        let bytes = self.bytes.get(..self.len).unwrap_or_default();
        core::str::from_utf8(bytes).unwrap_or_default()
    }
}

/// Every ASCII-whitespace-separated term must occur in the searchable text.
pub fn matches(search: &str, query: &str) -> bool {
    query
        .split_ascii_whitespace()
        .all(|term| search.contains(term))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_input_and_all_term_matching_are_exact() {
        let mut query = Query::default();
        for character in "Fi Re".chars() {
            assert!(insert(&mut query, character));
        }
        assert_eq!(query.as_str(), "fi re");
        assert!(matches("open firefox report", query.as_str()));
        assert!(!matches("open report", query.as_str()));
        assert!(!insert(&mut query, '\n'));

        query.clear();
        for _ in 0..MAX_QUERY_BYTES {
            assert!(insert(&mut query, 'x'));
        }
        assert!(!insert(&mut query, 'y'));
        assert_eq!(query.as_str().len(), MAX_QUERY_BYTES);
        assert!(query.backspace());
        assert!(insert(&mut query, 'Z'));
        assert!(query.as_str().ends_with('z'));
        assert!(!insert(&mut query, 'é'));
        query.clear();
        assert!(!insert(&mut query, 'é'));
        assert!(!query.backspace());
        assert_eq!(format!("{query:?}"), "\"\"");
    }
}
