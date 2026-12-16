//! One line of a filter list read as Adblock Plus reads it (DESIGN.md,
//! "Syntax"): what it is, and a network rule's parts.

use crate::pattern::Anchors;

/// The longest line read; a longer one is unsupported.
pub const MAX_LINE: usize = 4096;

/// What a request is, as a rule's type options name it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    /// A navigation: a page the person goes to, and each redirect on
    /// its way.
    Document,
    /// A frame's page.
    Subdocument,
    Stylesheet,
    Image,
    Script,
    XmlHttpRequest,
    Font,
    Media,
    Other,
    WebSocket,
}

impl Kind {
    pub(crate) const fn bit(self) -> u16 {
        1 << self as u16
    }
}

/// The kinds a rule with no type option applies to: all but a
/// navigation, as Adblock Plus has it.
pub(crate) const DEFAULT: u16 = Kind::Subdocument.bit()
    | Kind::Stylesheet.bit()
    | Kind::Image.bit()
    | Kind::Script.bit()
    | Kind::XmlHttpRequest.bit()
    | Kind::Font.bit()
    | Kind::Media.bit()
    | Kind::Other.bit()
    | Kind::WebSocket.bit();

/// What a line is.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Line {
    /// Empty, a comment (`!`) or the list's header (`[Adblock Plus 2.0]`).
    Comment,
    /// An element-hiding rule, `##`, `#@#` and their extended forms.
    Cosmetic,
    /// A regular-expression rule, `/.../`, which is not read.
    Regex,
    /// Syntax or an option this crate does not read; the rule is skipped.
    Unsupported,
    /// A rule whose type options name only requests td makes none of
    /// (`$popup`, `$webrtc`, ...); the rule is skipped.
    Inapplicable,
    Network(Rule),
}

/// A network rule's parts, as offsets into its line.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Rule {
    pub exception: bool,
    /// The pattern without its anchors or a `*` at either end.
    pub body: (usize, usize),
    pub anchors: Anchors,
    pub match_case: bool,
    /// `Some(true)` for `$third-party`, `Some(false)` for
    /// `$~third-party`.
    pub third_party: Option<bool>,
    /// The kinds it applies to, as `Kind::bit`s.
    pub kinds: u16,
    /// The value of `$domain=`, if any.
    pub domains: Option<(usize, usize)>,
}

/// `line`, its trailing white space already removed.
pub(crate) fn line(line: &[u8]) -> Line {
    if line.is_empty() || line.starts_with(b"!") || line.starts_with(b"[") {
        return Line::Comment;
    }
    if cosmetic(line) {
        return Line::Cosmetic;
    }
    if line.len() > MAX_LINE || !line.iter().all(u8::is_ascii_graphic) {
        return Line::Unsupported;
    }
    network(line).unwrap_or_else(|why| why)
}

/// A domain part holding none of `/*|@"!`, then `#`, an optional `@`,
/// an optional `?`, `$` or `%`, and `#`: Adblock Plus's element-hiding
/// separators and uBlock Origin's.
fn cosmetic(line: &[u8]) -> bool {
    let Some(hash) = line.iter().position(|&b| b == b'#') else {
        return false;
    };
    let (domains, rest) = line.split_at(hash);
    if domains.iter().any(|b| b"/*|@\"!".contains(b)) {
        return false;
    }
    let rest = rest.get(1..).unwrap_or_default();
    let rest = rest.strip_prefix(b"@").unwrap_or(rest);
    let rest = match rest.first() {
        Some(b'?' | b'$' | b'%') => rest.get(1..).unwrap_or_default(),
        _ => rest,
    };
    rest.starts_with(b"#")
}

fn network(line: &[u8]) -> Result<Line, Line> {
    let mut rule = Rule::default();
    let mut start = 0;
    if line.starts_with(b"@@") {
        rule.exception = true;
        start = 2;
    }
    let text = line.get(start..).ok_or(Line::Unsupported)?;
    // Options follow the first `$` from which the rest reads as a list of
    // them, as Adblock Plus's expression finds it; otherwise every `$`
    // is the pattern's.
    let (pattern_len, options) = match options_at(text, &mut 0) {
        Some(at) => (at, Some(at + 1)),
        None => (text.len(), None),
    };
    let pattern = text.get(..pattern_len).ok_or(Line::Unsupported)?;
    if pattern.len() >= 2 && pattern.starts_with(b"/") && pattern.ends_with(b"/") {
        return Err(Line::Regex);
    }
    let (mut from, mut to) = (0, pattern.len());
    if pattern.starts_with(b"||") {
        rule.anchors.host = true;
        from = 2;
    } else if pattern.starts_with(b"|") {
        rule.anchors.start = true;
        from = 1;
    }
    if to > from && pattern.get(to - 1) == Some(&b'|') {
        to -= 1;
        // `^|` is `^`: Adblock Plus drops the anchor after a final
        // separator, which matches the URL's end already.
        rule.anchors.end = !(to > from && pattern.get(to - 1) == Some(&b'^'));
    }
    while to > from && pattern.get(from) == Some(&b'*') {
        rule.anchors.start = false;
        rule.anchors.host = false;
        from += 1;
    }
    while to > from && pattern.get(to - 1) == Some(&b'*') {
        rule.anchors.end = false;
        to -= 1;
    }
    rule.body = (start + from, start + to);
    rule.kinds = DEFAULT;
    if let Some(at) = options {
        options_of(text, at, start, &mut rule)?;
    }
    Ok(Line::Network(rule))
}

/// The first `$` of `text` from which the rest is an option list:
/// comma-separated items, each an optional `~`, a name of letters,
/// digits, `-` and `_`, and an optional `=` and value. It is found in
/// one pass from the right: the rest after a `$` or a `,` is a list when
/// its first item is one and, if a `,` ends that item, the rest after
/// that `,` is a list too. An item is read only as far as its name, and
/// a name ends at the first byte that is none of a name's, which a `$`
/// and a `,` are, so no byte is read twice: `read` counts the bytes
/// read, at most `text`'s length.
fn options_at(text: &[u8], read: &mut usize) -> Option<usize> {
    // The nearest `,` to the right, and whether the rest after it is a
    // list.
    let mut comma: Option<usize> = None;
    let mut after_comma = false;
    let mut first = None;
    for (at, &byte) in text.iter().enumerate().rev() {
        if byte != b'$' && byte != b',' {
            continue;
        }
        let end = comma.unwrap_or(text.len());
        let item = text.get(at + 1..end).unwrap_or_default();
        let list = item_ok(item, read) && (comma.is_none() || after_comma);
        if byte == b'$' {
            if list {
                first = Some(at);
            }
        } else {
            comma = Some(at);
            after_comma = list;
        }
    }
    first
}

/// One item: an optional `~`, a name of letters, digits, `-` and `_`,
/// then the item's end or `=` and a value, which is not read.
fn item_ok(item: &[u8], read: &mut usize) -> bool {
    let item = item.strip_prefix(b"~").unwrap_or(item);
    let name = item
        .iter()
        .position(|&b| {
            *read += 1;
            !(b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
        .unwrap_or(item.len());
    name > 0 && matches!(item.get(name), None | Some(b'='))
}

/// The options of `text` (a line after its `@@`) from `at`; `start` is
/// where `text` begins in its line.
fn options_of(text: &[u8], at: usize, start: usize, rule: &mut Rule) -> Result<(), Line> {
    let (mut named, mut refused, mut foreign) = (0u16, 0u16, false);
    let mut item_at = at;
    for item in text.get(at..).unwrap_or_default().split(|&b| b == b',') {
        let negated = item.starts_with(b"~");
        let bare = item.strip_prefix(b"~").unwrap_or(item);
        let (name, value) = match bare.iter().position(|&b| b == b'=') {
            Some(eq) => (
                bare.get(..eq).unwrap_or_default(),
                Some(bare.get(eq + 1..).unwrap_or_default()),
            ),
            None => (bare, None),
        };
        let kind = match name {
            b"document" => Some(Kind::Document),
            b"subdocument" => Some(Kind::Subdocument),
            b"stylesheet" => Some(Kind::Stylesheet),
            b"image" => Some(Kind::Image),
            b"script" => Some(Kind::Script),
            b"xmlhttprequest" => Some(Kind::XmlHttpRequest),
            b"websocket" => Some(Kind::WebSocket),
            b"font" => Some(Kind::Font),
            b"media" => Some(Kind::Media),
            b"other" => Some(Kind::Other),
            _ => None,
        };
        match (name, value, kind) {
            (_, None, Some(kind)) if negated => refused |= kind.bit(),
            (_, None, Some(kind)) => named |= kind.bit(),
            // Requests td makes none of: named, the rule may apply to
            // nothing td asks; refused, they change nothing.
            (b"object" | b"object-subrequest" | b"ping" | b"popup" | b"webrtc", None, None) => {
                foreign |= !negated
            }
            (b"third-party", None, None) => rule.third_party = Some(!negated),
            (b"match-case", None, None) if !negated => rule.match_case = true,
            (b"domain", Some(value), None) if !negated && domains(value) => {
                let value_at = start + item_at + item.len() - value.len();
                rule.domains = Some((value_at, value_at + value.len()));
            }
            _ => return Err(Line::Unsupported),
        }
        item_at += item.len() + 1;
    }
    rule.kinds = if named != 0 || foreign {
        named & !refused
    } else {
        DEFAULT & !refused
    };
    if rule.kinds == 0 {
        return Err(Line::Inapplicable);
    }
    Ok(())
}

/// A `$domain=` value td reads: entries separated by `|`, each a host
/// name of letters, digits, `-` and `.`, `~` before one it excludes.
fn domains(value: &[u8]) -> bool {
    !value.is_empty()
        && value.split(|&b| b == b'|').all(|entry| {
            let name = entry.strip_prefix(b"~").unwrap_or(entry);
            !name.is_empty()
                && name
                    .iter()
                    .all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
    use super::*;

    fn rule(text: &str) -> Rule {
        match line(text.as_bytes()) {
            Line::Network(rule) => rule,
            other => panic!("{text}: {other:?}"),
        }
    }

    fn body<'a>(text: &'a str, rule: &Rule) -> &'a str {
        &text[rule.body.0..rule.body.1]
    }

    #[test]
    fn comments_headers_and_blanks_are_comments() {
        for text in ["", "! Title: EasyList", "[Adblock Plus 2.0]"] {
            assert_eq!(line(text.as_bytes()), Line::Comment, "{text}");
        }
    }

    #[test]
    fn element_hiding_is_told_from_a_network_rule() {
        for text in [
            "##.ad",
            "example.com##.ad",
            "example.com#@#.ad",
            "example.com#?#div:has-text(Ad)",
            "example.com#@?#div",
            "example.com#$#abort-on-property-read x",
            "example.com##+js(nobab)",
            "example.com#%#//scriptlet('x')",
            "~example.com,example.org##.ad-ü",
        ] {
            assert_eq!(line(text.as_bytes()), Line::Cosmetic, "{text}");
        }
        // A `#` after a path or a wildcard is the pattern's.
        assert!(matches!(line(b"||example.com/#ad##"), Line::Network(_)));
        assert!(matches!(line(b"/ads/*##"), Line::Network(_)));
        assert!(matches!(line(b"&ad=#x"), Line::Network(_)));
    }

    #[test]
    fn anchors_and_wildcards_at_the_ends_are_read() {
        let text = "||ads.example.com^";
        let r = rule(text);
        assert!(r.anchors.host && !r.anchors.start && !r.anchors.end);
        assert_eq!(body(text, &r), "ads.example.com^");
        let text = "|https://x.org/a.gif|";
        let r = rule(text);
        assert!(r.anchors.start && r.anchors.end && !r.anchors.host);
        assert_eq!(body(text, &r), "https://x.org/a.gif");
        // A wildcard at an end undoes that end's anchor.
        let text = "|*/ad/*|";
        let r = rule(text);
        assert_eq!(r.anchors, Anchors::default());
        assert_eq!(body(text, &r), "/ad/");
        let text = "@@||x.org^$image";
        let r = rule(text);
        assert!(r.exception && r.anchors.host);
        assert_eq!(body(text, &r), "x.org^");
        // A `|` after a final `^` is dropped, as Adblock Plus drops it.
        let text = "||x.org^|";
        let r = rule(text);
        assert!(r.anchors.host && !r.anchors.end);
        assert_eq!(body(text, &r), "x.org^");
        let text = "/a.gif|";
        assert!(rule(text).anchors.end);
    }

    #[test]
    fn regular_expressions_are_not_read() {
        assert_eq!(line(b"/banner[0-9]+/"), Line::Regex);
        assert_eq!(line(b"@@/ads?/$image"), Line::Regex);
        assert!(matches!(line(b"/ads/*"), Line::Network(_)));
    }

    #[test]
    fn types_default_to_all_but_a_navigation() {
        assert_eq!(rule("/ad.").kinds, DEFAULT);
        assert_eq!(DEFAULT & Kind::Document.bit(), 0);
        assert_eq!(rule("/ad.$image").kinds, Kind::Image.bit());
        assert_eq!(
            rule("/ad.$script,stylesheet").kinds,
            Kind::Script.bit() | Kind::Stylesheet.bit()
        );
        assert_eq!(rule("/ad.$~image").kinds, DEFAULT & !Kind::Image.bit());
        assert_eq!(rule("/ad.$websocket").kinds, Kind::WebSocket.bit());
        assert_eq!(
            rule("/ad.$~websocket").kinds,
            DEFAULT & !Kind::WebSocket.bit()
        );
        assert_eq!(line(b"/ad.$websocket,~websocket"), Line::Inapplicable);
        assert_eq!(rule("||x.org^$document").kinds, Kind::Document.bit());
        // A request td never makes beside one it does.
        assert_eq!(rule("/ad.$image,object").kinds, Kind::Image.bit());
        assert_eq!(rule("/ad.$~object").kinds, DEFAULT);
        assert_eq!(line(b"||x.org^$popup"), Line::Inapplicable);
        assert_eq!(line(b"||x.org^$popup,third-party"), Line::Inapplicable);
        assert_eq!(line(b"||x.org^$image,~image"), Line::Inapplicable);
    }

    #[test]
    fn party_case_and_domains_are_read() {
        assert_eq!(rule("/ad.$third-party").third_party, Some(true));
        assert_eq!(rule("/ad.$~third-party").third_party, Some(false));
        assert_eq!(rule("/ad.").third_party, None);
        assert!(rule("/Ad.$match-case").match_case);
        let text = "@@/ad.$image,domain=a.com|~b.a.com,third-party";
        let r = rule(text);
        let (from, to) = r.domains.unwrap();
        assert_eq!(&text[from..to], "a.com|~b.a.com");
        assert_eq!(r.kinds, Kind::Image.bit());
    }

    #[test]
    fn what_is_not_read_is_unsupported_never_half_read() {
        for text in [
            "||x.org^$redirect=noop.js,script",
            "||x.org^$important",
            "||x.org^$csp=script-src 'none'",
            "@@||x.org^$generichide",
            "@@||x.org^$elemhide",
            "||x.org^$domain=x.*",
            "||x.org^$domain=",
            "||x.org^$domain=a.com||b.com",
            "||x.org^$~match-case",
            "||x.org^$~domain=a.com",
            "||x.org^$IMAGE",
            "||例え.jp^",
        ] {
            assert_eq!(line(text.as_bytes()), Line::Unsupported, "{text}");
        }
        assert_eq!(
            line(&[b'a'; MAX_LINE + 1]),
            Line::Unsupported,
            "a line past the bound"
        );
        assert!(matches!(line(&[b'a'; MAX_LINE]), Line::Network(_)));
    }

    #[test]
    fn a_dollar_that_begins_no_option_list_is_the_patterns() {
        let text = "/ad$x/y";
        assert_eq!(body(text, &rule(text)), "/ad$x/y");
        let text = "/a$b$image";
        let r = rule(text);
        assert_eq!(body(text, &r), "/a$b");
        assert_eq!(r.kinds, Kind::Image.bit());
        // The first `$` that begins a list, as Adblock Plus reads it: here
        // `domain=x$image`, whose value no host name is.
        assert_eq!(line(b"/a$domain=x$image"), Line::Unsupported);
    }

    /// What `options_at` finds, by its definition: the first `$` from
    /// which the rest, split at each `,`, is items all valid.
    fn first_list(text: &[u8]) -> Option<usize> {
        let list = |rest: &[u8]| {
            !rest.is_empty()
                && rest.split(|&b| b == b',').all(|item| {
                    let item = item.strip_prefix(b"~").unwrap_or(item);
                    let name = item.split(|&b| b == b'=').next().unwrap();
                    !name.is_empty()
                        && name
                            .iter()
                            .all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                })
        };
        (0..text.len()).find(|&at| text[at] == b'$' && list(&text[at + 1..]))
    }

    #[test]
    fn the_option_list_found_in_one_pass_is_the_first() {
        const BYTES: &[u8] = b"$,=~a.";
        let mut text = Vec::new();
        for len in 0..=7u32 {
            for mut n in 0..BYTES.len().pow(len) {
                text.clear();
                for _ in 0..len {
                    text.push(BYTES[n % BYTES.len()]);
                    n /= BYTES.len();
                }
                assert_eq!(
                    options_at(&text, &mut 0),
                    first_list(&text),
                    "{}",
                    String::from_utf8_lossy(&text)
                );
            }
        }
    }

    /// A line of `$` each beginning what would be a list but for its
    /// end costs its length to read, not its length for each `$`.
    #[test]
    fn a_line_of_dollars_is_read_once() {
        let mut text = "a=$".repeat(MAX_LINE / 3 - 1);
        text.push_str("a=,");
        let mut read = 0;
        assert_eq!(options_at(text.as_bytes(), &mut read), None);
        assert!(read <= text.len(), "{read} of {}", text.len());
        assert!(matches!(line(text.as_bytes()), Line::Network(_)));
    }
}
