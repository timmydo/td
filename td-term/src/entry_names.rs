//! The names of a person's own launcher entries on their way from td-term,
//! which reads the file, through root to the launcher's card
//! (td-term/DESIGN.md, "Own launcher entries"): one copy of the grammar and
//! of the listing for td-term, td-authd and td-compositor.

/// As much as the launcher's filter takes, so a whole name can be typed.
pub const NAME_BYTES: usize = 64;
/// One listing goes in one 4096-byte message of the authority channel,
/// behind that answer's two bytes.
pub const LISTING_BYTES: usize = 4094;
/// The wrong line of a file that cannot be read at all.
pub const WHOLE_FILE: u32 = u32::MAX;

const LINE: usize = size_of::<u32>();

/// Printable ASCII, which is what the filter takes and every font here draws,
/// with no space at an end, no `=`, which ends a name in the file, and no first
/// `-`, which a program would take for an option.
pub fn valid(name: &str) -> bool {
    (1..=NAME_BYTES).contains(&name.len())
        && name
            .bytes()
            .all(|byte| (b' '..=b'~').contains(&byte) && byte != b'=')
        && !name.starts_with(['-', ' '])
        && !name.ends_with(' ')
}

/// The listing: the first wrong line, counted from 1, or 0, and each name
/// behind its length.
pub struct Listing<'a> {
    pub wrong: u32,
    names: &'a [u8],
}

impl<'a> Listing<'a> {
    /// `bytes` when they are exactly a listing.
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        if bytes.len() > LISTING_BYTES {
            return None;
        }
        let (wrong, names) = bytes.split_first_chunk::<LINE>()?;
        let mut rest = names;
        while !rest.is_empty() {
            rest = first(rest)?.1;
        }
        Some(Self {
            wrong: u32::from_be_bytes(*wrong),
            names,
        })
    }

    pub fn names(&self) -> impl Iterator<Item = &'a str> {
        let mut rest = self.names;
        core::iter::from_fn(move || {
            let (name, tail) = first(rest)?;
            rest = tail;
            Some(name)
        })
    }
}

fn first(names: &[u8]) -> Option<(&str, &[u8])> {
    let (length, rest) = names.split_first()?;
    let (name, rest) = rest.split_at_checked(usize::from(*length))?;
    let name = core::str::from_utf8(name).ok().filter(|name| valid(name))?;
    Some((name, rest))
}

/// What a listing of `names` takes.
pub fn listing_bytes<'a>(names: impl Iterator<Item = &'a str>) -> usize {
    names.fold(LINE, |sum, name| {
        sum.saturating_add(1).saturating_add(name.len())
    })
}

/// The listing's bytes in `storage`, or nothing if they do not fit.
pub fn write<'a, 'n>(
    storage: &'a mut [u8],
    wrong: u32,
    names: impl Iterator<Item = &'n str>,
) -> Option<&'a [u8]> {
    let mut used = LINE;
    storage
        .get_mut(..LINE)?
        .copy_from_slice(&wrong.to_be_bytes());
    for name in names {
        let end = used.checked_add(1)?.checked_add(name.len())?;
        let (length, bytes) = storage.get_mut(used..end)?.split_first_mut()?;
        *length = u8::try_from(name.len()).ok()?;
        bytes.copy_from_slice(name.as_bytes());
        used = end;
    }
    storage.get(..used)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_what_the_filter_takes_and_no_option() {
        let longest = [b'x'; NAME_BYTES + 1];
        let longest = core::str::from_utf8(&longest).unwrap_or_default();
        assert!(valid(&longest[1..]));
        assert!(!valid(longest));
        for good in ["a", "Box 2 Codex", "\"quoted\" $(id) ~"] {
            assert!(valid(good), "{good}");
        }
        for bad in [
            "",
            " a",
            "a ",
            "-a",
            "--command",
            "x=y",
            "a\nb",
            "a\0",
            "a\x1b[2J",
            "a\x7f",
            "B\u{fc}ro",
            "\u{202e}x",
        ] {
            assert!(!valid(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_listing_is_read_back_and_nothing_else_is_one() {
        let mut storage = [0; LISTING_BYTES];
        let names = ["Box 2 Codex", "n"];
        let bytes = write(&mut storage, 7, names.into_iter()).unwrap_or_default();
        assert_eq!(bytes, b"\0\0\0\x07\x0bBox 2 Codex\x01n");
        assert_eq!(bytes.len(), listing_bytes(names.into_iter()));
        let listing = Listing::parse(bytes);
        assert_eq!(listing.as_ref().map(|l| l.wrong), Some(7));
        assert!(listing.is_some_and(|l| l.names().eq(names)));
        assert!(Listing::parse(&[0; LINE]).is_some_and(|l| l.names().next().is_none()));
        for bad in [
            &b""[..],
            b"\0\0\0",
            b"\0\0\0\0\0",
            b"\0\0\0\0\x02a",
            b"\0\0\0\0\x01a\x01",
            b"\0\0\0\0\x01\n",
            b"\0\0\0\0\x02-a",
            b"\0\0\0\0\x03a=b",
            b"\0\0\0\0\x01\xff",
        ] {
            assert!(Listing::parse(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn a_full_listing_fits_and_one_name_more_does_not() {
        let mut storage = [0; LISTING_BYTES + 2];
        let one = LISTING_BYTES - LINE;
        let names = || core::iter::repeat_n("n", one / 2);
        let full = write(&mut storage, 0, names()).map(<[u8]>::len);
        assert_eq!(full, Some(LISTING_BYTES));
        assert!(Listing::parse(&storage[..LISTING_BYTES]).is_some_and(|l| l.names().eq(names())));
        storage[LISTING_BYTES..].copy_from_slice(b"\x01n");
        assert!(Listing::parse(&storage).is_none());
        let mut storage = [0; LISTING_BYTES];
        assert!(write(&mut storage, 0, names().chain(["n"])).is_none());
    }
}
