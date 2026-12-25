//! Name constraints (RFC 5280 4.2.1.10): the names a CA may vouch for.
use super::certificate::Certificate;
use super::der::{self, Element, Reader};
use super::name::{self, presented_dns};
use super::Error;

const PERMITTED: u8 = 0xa0;
const EXCLUDED: u8 = 0xa1;

/// How many comparisons of a name with a subtree one validation may make, as
/// both lists are the peer's.
pub(crate) struct Work(pub(crate) u32);

impl Work {
    fn step(&mut self) -> Result<(), Error> {
        self.0 = self.0.checked_sub(1).ok_or(Error::Limit)?;
        Ok(())
    }
}

/// The two lists of subtrees, their envelopes checked.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Constraints<'a> {
    permitted: &'a [u8],
    excluded: &'a [u8],
}

impl<'a> Constraints<'a> {
    /// From NameConstraints' contents. RFC 5280 forbids an empty one.
    pub(crate) fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        let mut contents = Reader::new(bytes);
        let permitted = contents.optional(PERMITTED)?;
        let excluded = contents.optional(EXCLUDED)?;
        contents.end()?;
        if permitted.is_none() && excluded.is_none() {
            return Err(Error::Encoding);
        }
        for list in [permitted, excluded].into_iter().flatten() {
            let mut subtrees = Subtrees(Reader::new(list));
            // GeneralSubtrees ::= SEQUENCE SIZE (1..MAX)
            let mut some = false;
            while let Some(base) = subtrees.next()? {
                some = true;
                let formed = match base.tag {
                    name::DNS => {
                        let host = base.value.strip_prefix(b".").unwrap_or(base.value);
                        base.value.is_empty() || name::hostname(host)
                    }
                    name::IP => {
                        let (_, mask) = base.value.split_at(base.value.len() / 2);
                        matches!(base.value.len(), 8 | 32) && is_prefix(mask)
                    }
                    name::RFC822
                    | name::URI
                    | name::REGISTERED_ID
                    | name::OTHER
                    | name::X400
                    | name::DIRECTORY
                    | name::EDI_PARTY => true,
                    _ => false,
                };
                if !formed {
                    return Err(Error::Encoding);
                }
            }
            if !some {
                return Err(Error::Encoding);
            }
        }
        Ok(Self {
            permitted: permitted.unwrap_or_default(),
            excluded: excluded.unwrap_or_default(),
        })
    }

    /// Whether every name `certificate` holds is one this CA may vouch for.
    pub(crate) fn check(
        &self,
        certificate: &Certificate<'_>,
        work: &mut Work,
    ) -> Result<(), Error> {
        // Even an empty subject is a directory name, so a constraint on those
        // refuses every certificate.
        self.check_name(name::DIRECTORY, certificate.subject, work)?;
        let mut names = Reader::new(certificate.alternative_names.unwrap_or_default());
        while !names.is_empty() {
            let name = names.any()?;
            self.check_name(name.tag, name.value, work)?;
        }
        Ok(())
    }

    fn check_name(&self, tag: u8, value: &[u8], work: &mut Work) -> Result<(), Error> {
        let mut excluded = Subtrees(Reader::new(self.excluded));
        while let Some(base) = excluded.next()? {
            work.step()?;
            if base.tag == tag && may_overlap(tag, base.value, value) {
                return Err(Error::Constraint);
            }
        }
        // Permitted subtrees bind only names of their own kind.
        let (mut bound, mut inside) = (false, false);
        let mut permitted = Subtrees(Reader::new(self.permitted));
        while let Some(base) = permitted.next()? {
            work.step()?;
            if base.tag == tag {
                bound = true;
                inside |= surely_inside(tag, base.value, value);
            }
        }
        if bound && !inside {
            return Err(Error::Constraint);
        }
        Ok(())
    }
}

struct Subtrees<'a>(Reader<'a>);

impl<'a> Subtrees<'a> {
    /// The next subtree's base; `minimum` and `maximum` must be absent, as
    /// RFC 5280 has them.
    fn next(&mut self) -> Result<Option<Element<'a>>, Error> {
        if self.0.is_empty() {
            return Ok(None);
        }
        let mut subtree = Reader::new(self.0.take(der::SEQUENCE)?);
        let base = subtree.any()?;
        subtree.end()?;
        Ok(Some(base))
    }
}

/// Whether an excluded `base` might cover any of `value`: a name td cannot
/// compare, or cannot read, counts as covered.
fn may_overlap(tag: u8, base: &[u8], value: &[u8]) -> bool {
    match tag {
        name::DNS => match presented_dns(value) {
            // A wildcard stands for names on both sides of its own depth.
            Some((parent, true)) => {
                dns_within(base, parent)
                    || dns_within(parent, base.strip_prefix(b".").unwrap_or(base))
            }
            Some((name, false)) => dns_within(base, name),
            None => true,
        },
        name::IP => ip_within(base, value),
        _ => true,
    }
}

/// Whether a permitted `base` covers all of `value`.
fn surely_inside(tag: u8, base: &[u8], value: &[u8]) -> bool {
    match tag {
        name::DNS => presented_dns(value).is_some_and(|(name, wildcard)| {
            dns_within(base, name)
                || (wildcard && base.strip_prefix(b".").is_some_and(|b| same(b, name)))
        }),
        name::IP => ip_within(base, value),
        _ => false,
    }
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// Whether `name` is `base` or below it. An empty base covers every name, and
/// one with a leading dot, as some CAs write, only those below.
fn dns_within(base: &[u8], name: &[u8]) -> bool {
    if base.is_empty() {
        return true;
    }
    let (base, below) = match base.strip_prefix(b".") {
        Some(base) => (base, true),
        None => (base, false),
    };
    let Some(at) = name.len().checked_sub(base.len()) else {
        return false;
    };
    let Some((head, tail)) = name.split_at_checked(at) else {
        return false;
    };
    same(tail, base) && ((head.is_empty() && !below) || head.last() == Some(&b'.'))
}

/// Whether a mask is ones and then zeros, the form of RFC 4632 that RFC 5280
/// asks for.
fn is_prefix(mask: &[u8]) -> bool {
    let mut rest = mask.iter().skip_while(|octet| **octet == 0xff);
    let edge = rest.next().copied().unwrap_or(0);
    edge.leading_ones() + edge.trailing_zeros() == 8 && rest.all(|octet| *octet == 0)
}

/// Whether an address is in `base`, an address and a mask of its length.
fn ip_within(base: &[u8], address: &[u8]) -> bool {
    let (network, mask) = base.split_at(base.len() / 2);
    network.len() == address.len()
        && network
            .iter()
            .zip(mask)
            .zip(address)
            .all(|((network, mask), octet)| network & mask == octet & mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dns_subtrees_cover_whole_labels() {
        for (base, name, inside) in [
            ("", "a.example", true),
            ("example", "example", true),
            ("example", "a.example", true),
            ("Example", "a.eXample", true),
            ("example", "badexample", false),
            ("a.example", "example", false),
            (".example", "a.example", true),
            (".example", "example", false),
        ] {
            assert_eq!(
                dns_within(base.as_bytes(), name.as_bytes()),
                inside,
                "{base} {name}"
            );
        }
    }

    #[test]
    fn wildcards_count_for_and_against() {
        for (base, name, excluded, permitted) in [
            // Covers a.b.example but also c.b.example.
            ("a.b.example", "*.b.example", true, false),
            ("b.example", "*.b.example", true, true),
            (".b.example", "*.b.example", true, true),
            ("c.example", "*.b.example", false, false),
            ("example", "*.b.example", true, true),
            ("b.example", "b..example", true, false),
        ] {
            let (base, name) = (base.as_bytes(), name.as_bytes());
            assert_eq!(may_overlap(name::DNS, base, name), excluded);
            assert_eq!(surely_inside(name::DNS, base, name), permitted);
        }
    }

    #[test]
    fn addresses_under_a_mask() {
        let ten = [10, 0, 0, 0, 255, 0, 0, 0];
        assert!(ip_within(&ten, &[10, 9, 8, 7]));
        assert!(!ip_within(&ten, &[11, 9, 8, 7]));
        assert!(!ip_within(&ten, &[10; 16]));
        assert!(ip_within(&[0; 8], &[1, 2, 3, 4]));
        assert!(ip_within(&[0; 32], &[7; 16]));
    }
}
