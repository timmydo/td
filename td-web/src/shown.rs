//! Addresses cut to a width with the site still in view (DESIGN.md,
//! "Addresses cut to fit"). Whoever owns a host is named at its end, so a
//! host is cut from the subdomain side, at a label, and a mark stands
//! wherever something was cut. Every place that shortens a host or an
//! address does it here.

use std::fmt;
use td_url::Url;

/// What stands where something was cut.
pub const CUT: &str = "…";

/// An address as shown: scheme, mark, host, mark, what follows, mark, a
/// piece not needed empty.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Shown<'a>([&'a str; 6]);

impl<'a> Shown<'a> {
    pub fn chars(self) -> impl Iterator<Item = char> + 'a {
        self.0.into_iter().flat_map(str::chars)
    }
}

impl fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|piece| f.write_str(piece))
    }
}

/// `text`, an address with or without its scheme, or a host alone, in at
/// most `room` cells.
pub fn address(text: &str, room: usize) -> Shown<'_> {
    let (scheme, authority, rest) = parts(text);
    cut(scheme, authority, rest, room)
}

/// `url` without its scheme, in at most `room` cells.
pub fn bare(url: &Url, room: usize) -> Shown<'_> {
    let origin = url.origin();
    let authority = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    cut("", authority, url.path_and_query(), room)
}

/// The cells `url` needs before its site is shown whole, with its scheme
/// and the marks of what is cut.
pub fn least(url: &Url) -> usize {
    let (scheme, authority, _) = parts(url.origin());
    width(scheme) + width(authority).min(1 + width(owner(authority))) + 1
}

/// The column of `text` painted at cell `at` of `address(text, room)`,
/// past its end the end of what it shows. A mark stands for the start of
/// the piece after it.
pub fn column(text: &str, room: usize, at: usize) -> usize {
    let (scheme, authority, _) = parts(text);
    let site = width(scheme) + width(authority);
    let Shown([scheme, before, host, inside, rest, _]) = address(text, room);
    let (host_at, rest_at) = if inside.is_empty() {
        (site.saturating_sub(width(host)), site)
    } else {
        let own = width(owner(authority));
        (site.saturating_sub(own), site.saturating_sub(width(rest)))
    };
    let mut cell = 0;
    for (piece, start) in [
        (scheme, 0),
        (before, host_at),
        (host, host_at),
        (inside, rest_at),
        (rest, rest_at),
    ] {
        let end = cell + width(piece);
        if at < end {
            return start + at.saturating_sub(cell);
        }
        cell = end;
    }
    rest_at + width(rest)
}

fn width(text: &str) -> usize {
    text.chars().count()
}

/// The first `count` characters of `text`.
fn prefix(text: &str, count: usize) -> &str {
    let end = text.char_indices().nth(count).map_or(text.len(), |c| c.0);
    text.get(..end).unwrap_or_default()
}

/// The last `count` characters of `text`.
fn suffix(text: &str, count: usize) -> &str {
    let skip = width(text).saturating_sub(count);
    let start = text.char_indices().nth(skip).map_or(text.len(), |c| c.0);
    text.get(start..).unwrap_or_default()
}

/// The scheme with its slashes, the host with its port, and the rest.
/// Words typed for a search have no host.
fn parts(text: &str) -> (&str, &str, &str) {
    let scheme = ["https://", "http://"]
        .into_iter()
        .find(|scheme| text.starts_with(scheme))
        .unwrap_or_default();
    let after = text.get(scheme.len()..).unwrap_or_default();
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let (authority, rest) = after.split_at_checked(end).unwrap_or((after, ""));
    if authority.contains(char::is_whitespace) {
        return ("", "", text);
    }
    (scheme, authority, rest)
}

/// The end of `authority` that says whose it is, its port with it. td has
/// no public suffix list: the last two labels, or three under a country's
/// two letters where the label before them is short enough to be the
/// registry's (`co.uk`, `gouv.fr`). An IP address is whole.
fn owner(authority: &str) -> &str {
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if host.starts_with('[') {
        return host;
    }
    let name = host.split_once(':').map_or(host, |(name, _)| name);
    let name = name.strip_suffix('.').unwrap_or(name);
    let mut labels = name.rsplit('.');
    let last = labels.next().unwrap_or_default();
    if last.bytes().all(|b| b.is_ascii_digit()) {
        return host;
    }
    let second = labels.next().unwrap_or_default();
    let count = if last.len() == 2 && second.len() <= 4 {
        3
    } else {
        2
    };
    name.rmatch_indices('.')
        .nth(count - 1)
        .and_then(|(at, _)| host.get(at + 1..))
        .unwrap_or(host)
}

/// The most of `authority`'s end that begins at a label and fits `room`
/// cells, never less than its owner. A name before the host never stays.
fn labels(authority: &str, room: usize) -> &str {
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let owner = owner(authority);
    let subdomains = host.len().saturating_sub(owner.len());
    std::iter::once(0)
        .chain(host.match_indices('.').map(|(at, _)| at + 1))
        .take_while(|at| *at < subdomains)
        .filter_map(|at| host.get(at..))
        .find(|end| width(end) <= room)
        .unwrap_or(owner)
}

fn cut<'a>(scheme: &'a str, authority: &'a str, rest: &'a str, room: usize) -> Shown<'a> {
    let site = width(scheme) + width(authority);
    if site + width(rest) <= room {
        return Shown([scheme, "", authority, "", rest, ""]);
    }
    let more = if rest.is_empty() { "" } else { CUT };
    if site + width(more) <= room {
        let rest = prefix(rest, room - site - width(more));
        return Shown([scheme, "", authority, "", rest, more]);
    }
    // The subdomains go first, then the scheme, then the mark of a cut
    // path. The owner is cut only where the room is less than it alone.
    let owner = owner(authority);
    // With no host there is only the rest to mark.
    let before = if owner.is_empty() && !more.is_empty() {
        ""
    } else {
        CUT
    };
    for (scheme, more) in [(scheme, more), ("", more), ("", "")] {
        let left = room.checked_sub(width(scheme) + width(before) + width(more));
        if let Some(left) = left.filter(|left| width(owner) <= *left) {
            let end = labels(authority, left);
            return Shown([scheme, before, end, "", "", more]);
        }
    }
    if width(owner) <= room {
        return Shown(["", "", owner, "", "", ""]);
    }
    // Both ends, the mark between them, so it reads as no other name.
    let Some(left) = room.checked_sub(1) else {
        return Shown([""; 6]);
    };
    let head = left / 2;
    Shown([
        "",
        "",
        prefix(owner, head),
        CUT,
        suffix(owner, left - head),
        "",
    ])
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    fn at(text: &str, room: usize) -> String {
        let shown = address(text, room);
        assert!(shown.chars().count() <= room, "{text} in {room}");
        assert!(shown.chars().eq(shown.to_string().chars()));
        shown.to_string()
    }

    #[test]
    fn a_long_path_or_fragment_is_cut_after_the_site() {
        assert_eq!(at("https://a.example/b", 40), "https://a.example/b");
        assert_eq!(at("https://a.example/bcdef", 22), "https://a.example/bcd…");
        assert_eq!(
            at("https://a.example/#        https://www.bank.example/", 30),
            "https://a.example/#        ht…"
        );
        assert_eq!(
            at("https://a.example/#é尾é尾é尾", 22),
            "https://a.example/#é尾…"
        );
        assert_eq!(at("https://a.example/b", 18), "https://a.example…");
    }

    #[test]
    fn a_long_host_loses_whole_subdomains_and_keeps_its_owner() {
        let host = "https://www.bank.example.login.session.evil.example/p";
        assert_eq!(
            at(host, 52),
            "https://www.bank.example.login.session.evil.example…"
        );
        assert_eq!(
            at(host, 51),
            "https://…bank.example.login.session.evil.example…"
        );
        assert_eq!(at(host, 40), "https://…login.session.evil.example…");
        assert_eq!(at(host, 25), "https://…evil.example…");
        // Then the scheme, then the mark of the path.
        assert_eq!(at(host, 21), "…evil.example…");
        assert_eq!(at(host, 13), "…evil.example");
        assert_eq!(at(host, 12), "evil.example");
        // A label is never shown in part: its end could be another name.
        assert_eq!(
            at("https://notbank.evil.example/", 28),
            "https://…evil.example…"
        );
        assert_eq!(at("https://not-bank.example/", 20), "…not-bank.example…");
    }

    #[test]
    fn a_site_wider_than_the_room_is_cut_inside() {
        assert_eq!(
            at("https://bank-example-login.example/", 13),
            "bank-e…xample"
        );
        assert_eq!(at("https://evil.example/", 1), "…");
        assert_eq!(at("https://evil.example/", 0), "");
        assert_eq!(at("", 0), "");
        assert_eq!(at("", 9), "");
    }

    #[test]
    fn the_owner_is_the_end_of_the_name() {
        for (host, own) in [
            ("a.b.evil.example", "evil.example"),
            ("a.b.evil.example:8443", "evil.example:8443"),
            ("www.shop.co.uk", "shop.co.uk"),
            ("impots.gouv.fr", "impots.gouv.fr"),
            ("www.example.de", "example.de"),
            ("co.uk", "co.uk"),
            ("localhost", "localhost"),
            ("www.xn--bnk-ela.example", "xn--bnk-ela.example"),
            ("10.20.30.40", "10.20.30.40"),
            ("10.20.30.40:81", "10.20.30.40:81"),
            ("[2001:db8::1]:81", "[2001:db8::1]:81"),
            ("bank.example@a.evil.example", "evil.example"),
            ("a.evil.example.", "evil.example."),
        ] {
            assert_eq!(owner(host), own, "{host}");
        }
        assert_eq!(at("https://10.20.30.40/", 9), "10.2…0.40");
    }

    #[test]
    fn a_name_before_the_host_is_cut_first() {
        let text = "https://www.bank.example@evil.example/login";
        assert_eq!(at(text, 30), "https://…evil.example…");
    }

    #[test]
    fn a_cell_stands_for_the_character_painted_in_it() {
        for text in [
            "https://www.bank.example.a-very-long-label.evil.example/path/to",
            "https://evil.example/#é尾é尾é尾",
            "https://bank-example-login.example:81/",
            "a.b.evil.example",
            "words for a search",
        ] {
            let whole: Vec<char> = text.chars().collect();
            for room in 0..70 {
                let shown: Vec<char> = address(text, room).chars().collect();
                let mut last = 0;
                for (at, c) in shown.iter().enumerate() {
                    let place = column(text, room, at);
                    assert!(place >= last, "{text} in {room} at {at}");
                    last = place;
                    if *c != '…' {
                        assert_eq!(whole[place], *c, "{text} in {room} at {at}");
                    }
                }
                let end = column(text, room, shown.len());
                assert!(end >= last && end <= whole.len());
                if shown.len() == whole.len() {
                    assert_eq!(end, whole.len());
                }
            }
        }
    }

    #[test]
    fn an_address_with_no_host_is_marked_once() {
        assert_eq!(at("https:///path", 5), "…");
        assert_eq!(at("https:///path", 1), "…");
        assert_eq!(at("https:///path", 10), "https:///…");
    }

    #[test]
    fn a_bare_address_or_host_is_cut_alike() {
        let url = Url::parse("https://a.b.evil.example/https://bank.example/").unwrap();
        assert_eq!(
            bare(&url, 60).to_string(),
            "a.b.evil.example/https://bank.example/"
        );
        assert_eq!(bare(&url, 16).to_string(), "…b.evil.example…");
        assert_eq!(at("a.b.evil.example", 15), "…b.evil.example");
        assert_eq!(at("words for a search.example", 9), "words fo…");
    }

    #[test]
    fn the_least_room_shows_the_site_with_its_scheme() {
        for text in [
            "https://evil.example/path",
            "https://a.evil.example/path",
            "https://login.session.evil.example:81/path",
            "http://10.20.30.40/path",
        ] {
            let url = Url::parse(text).unwrap();
            let shown = at(text, least(&url));
            assert!(shown.starts_with("http"), "{shown}");
            let site = owner(parts(url.origin()).1);
            assert!(shown.contains(site), "{shown}");
            assert!(!at(text, least(&url) - 1).starts_with("http"));
        }
    }
}
