//! A network rule's pattern matched against a URL, and the tokens both
//! are indexed by (DESIGN.md, "Syntax" and "The index").

/// What a check may spend, in byte comparisons and bytes of rule text
/// read again; past it the check stops undecided.
pub(crate) struct Work {
    left: usize,
}

/// A check that spent its work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Exhausted;

impl Work {
    pub(crate) const fn new(left: usize) -> Self {
        Self { left }
    }

    pub(crate) fn spend(&mut self, units: usize) -> Result<(), Exhausted> {
        self.left = self.left.checked_sub(units).ok_or(Exhausted)?;
        Ok(())
    }
}

/// A byte a token is made of.
pub(crate) const fn token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'%'
}

/// A byte `^` matches: any ASCII byte but a letter, a digit, `_`, `-`,
/// `.` and `%`.
const fn separator(byte: u8) -> bool {
    byte < 0x80 && !byte.is_ascii_alphanumeric() && !matches!(byte, b'_' | b'-' | b'.' | b'%')
}

/// A token's key: FNV-1a over its bytes in lower case, never 0, which
/// keys the rules with no token.
pub(crate) fn hash(token: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &byte in token {
        hash ^= u32::from(byte.to_ascii_lowercase());
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash.max(1)
}

/// Each maximal run of token bytes in `text`, as its start and end.
pub(crate) fn runs(text: &[u8]) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut at = 0;
    core::iter::from_fn(move || {
        let start = at + text.get(at..)?.iter().position(|&b| token_byte(b))?;
        let end = text
            .get(start..)?
            .iter()
            .position(|&b| !token_byte(b))
            .map_or(text.len(), |run| start + run);
        at = end;
        Some((start, end))
    })
}

/// Tokens too common to key a rule by while another is had: nearly every
/// URL holds them.
const COMMON: &[&[u8]] = &[b"http", b"https", b"www", b"com", b"net", b"org", b"js"];

/// The key a rule is indexed under, where its run begins in the body,
/// and whether a URL it matches holds that token in its host.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Key {
    pub hash: u32,
    pub at: usize,
    pub in_host: bool,
}

/// A byte a host name is written with.
const fn host_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-'
}

/// The key a rule is indexed under: of the runs of token bytes in its
/// body that a URL it matches must hold as a whole token, the longest,
/// one too common only when there is no other; 0 when it has none. A
/// run is whole when nothing that could lengthen it touches it: a `*`
/// beside it, or the body's edge where the rule is not anchored there.
/// A host-anchored body that is a host name up to the run's end matches
/// only where the run is a label of the URL's host.
pub(crate) fn key(body: &[u8], anchors: Anchors) -> Key {
    let mut best: Option<(usize, usize, usize)> = None;
    for (start, end) in runs(body) {
        let before = match start.checked_sub(1) {
            None => anchors.start || anchors.host,
            Some(at) => body.get(at) != Some(&b'*'),
        };
        let after = match body.get(end) {
            None => anchors.end,
            Some(&byte) => byte != b'*',
        };
        let Some(token) = body.get(start..end) else {
            continue;
        };
        if !before || !after {
            continue;
        }
        let common = COMMON.iter().any(|c| c.eq_ignore_ascii_case(token));
        let score = if common { 1 } else { token.len() + 1 };
        if best.is_none_or(|(best, _, _)| score > best) {
            best = Some((score, start, end));
        }
    }
    let Some((_, start, end)) = best else {
        return Key {
            hash: 0,
            at: 0,
            in_host: false,
        };
    };
    let head = body.get(..end).unwrap_or_default();
    Key {
        hash: hash(body.get(start..end).unwrap_or_default()),
        at: start,
        in_host: anchors.host && head.iter().all(|&b| host_byte(b)),
    }
}

/// How a body is tied to the URL: at its start (`|`), at the start of
/// its host or of a label in it (`||`), at its end (`|`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Anchors {
    pub start: bool,
    pub host: bool,
    pub end: bool,
}

/// A pattern's body, its anchors removed and no `*` at either end.
pub(crate) struct Pattern<'a> {
    pub body: &'a [u8],
    pub anchors: Anchors,
    pub match_case: bool,
}

impl Pattern<'_> {
    /// Whether the pattern matches `url` with its first segment at `at`.
    pub(crate) fn matches_at(
        &self,
        url: &[u8],
        at: usize,
        work: &mut Work,
    ) -> Result<bool, Exhausted> {
        Matcher {
            url,
            case: self.match_case,
            end: self.anchors.end,
        }
        .anchored(self.body, at, work)
    }

    /// Whether the pattern matches `url`, whose host is `host`, a range
    /// of it.
    pub(crate) fn matches(
        &self,
        url: &[u8],
        host: (usize, usize),
        work: &mut Work,
    ) -> Result<bool, Exhausted> {
        let at = Matcher {
            url,
            case: self.match_case,
            end: self.anchors.end,
        };
        if self.anchors.host {
            let (start, end) = host;
            // The host's start, and each place after a dot in it.
            let labels = core::iter::once(start).chain(
                url.get(start..end)
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .filter(|(_, &b)| b == b'.')
                    .map(move |(i, _)| start + i + 1),
            );
            for label in labels {
                if at.anchored(self.body, label, work)? {
                    return Ok(true);
                }
            }
            Ok(false)
        } else if self.anchors.start {
            at.anchored(self.body, 0, work)
        } else {
            at.rest(self.body.split(|&b| b == b'*'), 0, work)
        }
    }
}

struct Matcher<'u> {
    url: &'u [u8],
    case: bool,
    end: bool,
}

impl Matcher<'_> {
    /// The body's first segment matched exactly at `at`, the rest after.
    fn anchored(&self, body: &[u8], at: usize, work: &mut Work) -> Result<bool, Exhausted> {
        let mut segments = body.split(|&b| b == b'*');
        let first = segments.next().unwrap_or_default();
        let mut rest = segments.peekable();
        match self.segment_at(first, at, work)? {
            None => Ok(false),
            Some(end) if rest.peek().is_none() => Ok(!self.end || end == self.url.len()),
            Some(end) => self.rest(rest, end, work),
        }
    }

    /// Each segment found after the one before, leftmost first, which
    /// finds a match whenever there is one; the last at the URL's end
    /// when the pattern is anchored there.
    fn rest<'p>(
        &self,
        segments: impl Iterator<Item = &'p [u8]>,
        from: usize,
        work: &mut Work,
    ) -> Result<bool, Exhausted> {
        let mut segments = segments.peekable();
        let mut at = from;
        while let Some(segment) = segments.next() {
            if segments.peek().is_none() && self.end {
                return self.at_end(segment, at, work);
            }
            match self.find(segment, at, work)? {
                Some(end) => at = end,
                None => return Ok(false),
            }
        }
        Ok(true)
    }

    /// Where `segment` matched at `at` ends; `^` matches a separator or
    /// the URL's end.
    fn segment_at(
        &self,
        segment: &[u8],
        at: usize,
        work: &mut Work,
    ) -> Result<Option<usize>, Exhausted> {
        let mut i = at;
        for &p in segment {
            work.spend(1)?;
            match self.url.get(i) {
                Some(&u) if p == b'^' && separator(u) => i += 1,
                None if p == b'^' => {}
                Some(&u) if p != b'^' && self.same(p, u) => i += 1,
                _ => return Ok(None),
            }
        }
        Ok(Some(i))
    }

    /// The end of `segment`'s leftmost match at or after `from`.
    fn find(
        &self,
        segment: &[u8],
        from: usize,
        work: &mut Work,
    ) -> Result<Option<usize>, Exhausted> {
        for at in from..=self.url.len() {
            if let Some(end) = self.segment_at(segment, at, work)? {
                return Ok(Some(end));
            }
        }
        Ok(None)
    }

    /// Whether `segment` matches at or after `from`, ending at the URL's
    /// end. A segment consumes at most its length, so only the last
    /// places are tried.
    fn at_end(&self, segment: &[u8], from: usize, work: &mut Work) -> Result<bool, Exhausted> {
        let len = self.url.len();
        for at in from.max(len.saturating_sub(segment.len()))..=len {
            if self.segment_at(segment, at, work)? == Some(len) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn same(&self, pattern: u8, url: u8) -> bool {
        if self.case {
            pattern == url
        } else {
            pattern.eq_ignore_ascii_case(&url)
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
    use super::*;

    fn matches(body: &str, anchors: Anchors, url: &str) -> bool {
        let host_start = url.find("://").map_or(0, |at| at + 3);
        let host_end = url
            .get(host_start..)
            .and_then(|rest| rest.find(['/', '?', '#', ':']))
            .map_or(url.len(), |at| host_start + at);
        Pattern {
            body: body.as_bytes(),
            anchors,
            match_case: false,
        }
        .matches(
            url.as_bytes(),
            (host_start, host_end),
            &mut Work::new(usize::MAX),
        )
        .unwrap()
    }

    const NONE: Anchors = Anchors {
        start: false,
        host: false,
        end: false,
    };
    const HOST: Anchors = Anchors {
        start: false,
        host: true,
        end: false,
    };

    #[test]
    fn a_separator_is_neither_a_letter_a_digit_nor_one_of_four() {
        for byte in *b"/?:=&!" {
            assert!(separator(byte), "{}", byte as char);
        }
        for byte in [b'a', b'Z', b'0', b'_', b'-', b'.', b'%', 0x80] {
            assert!(!separator(byte), "{byte}");
        }
        assert!(matches("ad^", NONE, "https://x.org/ad?q"));
        assert!(matches("ad^", NONE, "https://x.org/ad"));
        assert!(!matches("ad^", NONE, "https://x.org/ad.js"));
        assert!(!matches("ad^", NONE, "https://x.org/ad-1"));
    }

    #[test]
    fn a_host_anchor_matches_at_a_label_of_the_host_alone() {
        assert!(matches(
            "ads.example.com^",
            HOST,
            "https://ads.example.com/x"
        ));
        assert!(matches(
            "ads.example.com^",
            HOST,
            "https://a.ads.example.com"
        ));
        assert!(!matches(
            "ads.example.com^",
            HOST,
            "https://notads.example.com/"
        ));
        assert!(!matches(
            "ads.example.com^",
            HOST,
            "https://ads.example.com.evil.org/"
        ));
        // Not in the path, though the text is there after a dot.
        assert!(!matches(
            "ads.example.com^",
            HOST,
            "https://x.org/a.ads.example.com/"
        ));
    }

    #[test]
    fn wildcards_and_the_end_anchor() {
        assert!(matches(
            "/ads/*/banner",
            NONE,
            "https://x.org/ads/1/2/banner.png"
        ));
        assert!(!matches("/ads/*/banner", NONE, "https://x.org/banner/ads/"));
        let end = Anchors { end: true, ..NONE };
        assert!(matches(".gif", end, "https://x.org/a.gif"));
        assert!(!matches(".gif", end, "https://x.org/a.gif?x"));
        // The last of several occurrences is the one at the end.
        assert!(matches(".gif", end, "https://x.org/a.gif/b.gif"));
        assert!(matches("/a/*.gif", end, "https://x.org/a/b.gif/c.gif"));
        let start = Anchors {
            start: true,
            ..NONE
        };
        assert!(matches("https://x.", start, "https://x.org/"));
        assert!(!matches("x.org", start, "https://x.org/"));
        let both = Anchors {
            start: true,
            end: true,
            ..NONE
        };
        assert!(matches("https://x.org/a.gif", both, "https://x.org/a.gif"));
        assert!(!matches(
            "https://x.org/a.gif",
            both,
            "https://x.org/a.gif?x"
        ));
    }

    #[test]
    fn case_is_ignored_unless_asked() {
        assert!(matches("/BANNER", NONE, "https://x.org/banner"));
        let exact = Pattern {
            body: b"/BANNER",
            anchors: NONE,
            match_case: true,
        };
        let url = b"https://x.org/banner";
        assert!(!exact
            .matches(url, (8, 13), &mut Work::new(usize::MAX))
            .unwrap());
    }

    #[test]
    fn a_key_is_a_whole_token_and_the_longest() {
        let hash_of = |body: &[u8], anchors| key(body, anchors).hash;
        assert_eq!(hash_of(b"ads.example.com^", HOST), hash(b"example"));
        // Unanchored at its start, "ads" could be the end of "fooads".
        assert_eq!(hash_of(b"ads^", NONE), 0);
        assert_eq!(hash_of(b"/ads^", NONE), hash(b"ads"));
        // Beside a wildcard a run is no whole token.
        assert_eq!(hash_of(b"/banner*", NONE), 0);
        assert_eq!(hash_of(b"/banner", end_only()), hash(b"banner"));
        // A common token keys a rule only with no other.
        assert_eq!(hash_of(b"/www/", NONE), hash(b"www"));
        assert_eq!(hash_of(b"/www/ad/", NONE), hash(b"ad"));
        assert_eq!(hash(b"ADS"), hash(b"ads"));
        assert_ne!(hash(b""), 0);
    }

    #[test]
    fn a_key_in_a_host_anchored_name_is_in_the_host() {
        assert!(key(b"ads.example.com^", HOST).in_host);
        assert!(key(b"ads-example.com/x", HOST).in_host);
        // The longest run is past the host's end.
        assert!(!key(b"ad.com/advertisement/", HOST).in_host);
        assert!(!key(b"ads.example.com^", NONE).in_host);
        assert!(!key(b"ads.example.com^", end_only()).in_host);
    }

    fn end_only() -> Anchors {
        Anchors { end: true, ..NONE }
    }

    #[test]
    fn work_is_spent_and_runs_out() {
        let pattern = Pattern {
            body: b"zzzz",
            anchors: NONE,
            match_case: false,
        };
        let url = [b'z'; 64];
        let mut few = Work::new(5);
        assert_eq!(pattern.matches(&url[..3], (0, 0), &mut few), Err(Exhausted));
        let mut enough = Work::new(1000);
        assert_eq!(pattern.matches(&url, (0, 0), &mut enough), Ok(true));
    }
}
