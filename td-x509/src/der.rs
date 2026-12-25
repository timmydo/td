//! A reader of DER: single-octet tags and minimal definite lengths below
//! 64 KiB, which is every field a certificate this crate takes can hold.
use super::Error;

pub(crate) const BOOLEAN: u8 = 0x01;
pub(crate) const INTEGER: u8 = 0x02;
pub(crate) const BIT_STRING: u8 = 0x03;
pub(crate) const OCTET_STRING: u8 = 0x04;
pub(crate) const OID: u8 = 0x06;
pub(crate) const UTC_TIME: u8 = 0x17;
pub(crate) const GENERALIZED_TIME: u8 = 0x18;
pub(crate) const SEQUENCE: u8 = 0x30;

/// One tag, length and value; `encoded` is all three.
#[derive(Clone, Copy, Debug)]
pub struct Element<'a> {
    pub tag: u8,
    pub encoded: &'a [u8],
    pub value: &'a [u8],
}

/// What is left of a run of elements. `Err` leaves it anywhere: a caller
/// that sees one stops.
#[derive(Clone, Copy, Debug)]
pub struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { rest: bytes }
    }

    pub fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }

    fn byte(&mut self) -> Result<u8, Error> {
        let (&byte, rest) = self.rest.split_first().ok_or(Error::Encoding)?;
        self.rest = rest;
        Ok(byte)
    }

    /// The next element, whatever its tag.
    pub fn any(&mut self) -> Result<Element<'a>, Error> {
        let start = self.rest;
        let tag = self.byte()?;
        if tag & 0x1f == 0x1f {
            return Err(Error::Encoding);
        }
        let length = match self.byte()? {
            short @ 0..=0x7f => usize::from(short),
            0x81 => match self.byte()? {
                0..=0x7f => return Err(Error::Encoding),
                length => usize::from(length),
            },
            0x82 => match (self.byte()?, self.byte()?) {
                (0, _) => return Err(Error::Encoding),
                (high, low) => usize::from(u16::from_be_bytes([high, low])),
            },
            _ => return Err(Error::Encoding),
        };
        let (value, rest) = self.rest.split_at_checked(length).ok_or(Error::Encoding)?;
        self.rest = rest;
        let used = start.len() - rest.len();
        Ok(Element {
            tag,
            encoded: start.get(..used).ok_or(Error::Encoding)?,
            value,
        })
    }

    pub fn element(&mut self, tag: u8) -> Result<Element<'a>, Error> {
        let element = self.any()?;
        if element.tag != tag {
            return Err(Error::Encoding);
        }
        Ok(element)
    }

    /// The value of the next element, which must have this tag.
    pub fn take(&mut self, tag: u8) -> Result<&'a [u8], Error> {
        self.element(tag).map(|element| element.value)
    }

    /// The value of the next element if it has this tag, and nothing read
    /// otherwise.
    pub fn optional(&mut self, tag: u8) -> Result<Option<&'a [u8]>, Error> {
        if self.rest.first() == Some(&tag) {
            self.take(tag).map(Some)
        } else {
            Ok(None)
        }
    }

    pub fn end(self) -> Result<(), Error> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(Error::Encoding)
        }
    }
}

/// The contents of the one element `bytes` must be.
pub(crate) fn whole(bytes: &[u8], tag: u8) -> Result<&[u8], Error> {
    let mut reader = Reader::new(bytes);
    let value = reader.take(tag)?;
    reader.end()?;
    Ok(value)
}

/// A BIT STRING's octets and how many low bits of the last are unused; those
/// must be zero.
pub(crate) fn bit_string(value: &[u8]) -> Result<(&[u8], u8), Error> {
    let (&unused, bits) = value.split_first().ok_or(Error::Encoding)?;
    let last = *bits.last().ok_or(Error::Encoding)?;
    if unused > 7 || last & ((1u8 << unused) - 1) != 0 {
        return Err(Error::Encoding);
    }
    Ok((bits, unused))
}

/// A BIT STRING holding whole octets, as keys and signatures are.
pub(crate) fn octets(value: &[u8]) -> Result<&[u8], Error> {
    match bit_string(value)? {
        (bytes, 0) => Ok(bytes),
        _ => Err(Error::Encoding),
    }
}

/// An INTEGER's contents, minimal; its sign and size are the caller's to ask.
pub(crate) fn integer(value: &[u8]) -> Result<&[u8], Error> {
    match value {
        [] => Err(Error::Encoding),
        [0, second, ..] if second & 0x80 == 0 => Err(Error::Encoding),
        [0xff, second, ..] if second & 0x80 != 0 => Err(Error::Encoding),
        _ => Ok(value),
    }
}

pub(crate) fn boolean(value: &[u8]) -> Result<bool, Error> {
    match value {
        [0xff] => Ok(true),
        [0] => Ok(false),
        _ => Err(Error::Encoding),
    }
}

/// An OBJECT IDENTIFIER's contents: whole, minimal base-128 arcs.
pub(crate) fn oid(value: &[u8]) -> Result<&[u8], Error> {
    let mut start = true;
    for byte in value {
        if start && *byte == 0x80 {
            return Err(Error::Encoding);
        }
        start = byte & 0x80 == 0;
    }
    if start && !value.is_empty() {
        Ok(value)
    } else {
        Err(Error::Encoding)
    }
}

/// Seconds since 1970 of a `UTCTime` or `GeneralizedTime` in RFC 5280's
/// form: whole seconds, Zulu, no fraction. Earlier years are refused.
pub(crate) fn time(element: Element<'_>) -> Result<u64, Error> {
    let digits = match (element.tag, element.value) {
        (UTC_TIME, [digits @ .., b'Z']) if digits.len() == 12 => digits,
        (GENERALIZED_TIME, [digits @ .., b'Z']) if digits.len() == 14 => digits,
        _ => return Err(Error::Encoding),
    };
    if !digits.iter().all(u8::is_ascii_digit) {
        return Err(Error::Encoding);
    }
    let mut pairs = digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[tens, ones]| u64::from(tens - b'0') * 10 + u64::from(ones - b'0'));
    let mut pair = || pairs.next().ok_or(Error::Encoding);
    let year = if element.tag == UTC_TIME {
        match pair()? {
            year @ 0..=49 => 2000 + year,
            year => 1900 + year,
        }
    } else {
        pair()? * 100 + pair()?
    };
    let (month, day, hour, minute, second) = (pair()?, pair()?, pair()?, pair()?, pair()?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let length = |month| match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if year < 1970
        || !(1..=12).contains(&month)
        || !(1..=length(month)).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return Err(Error::Encoding);
    }
    let past = year - 1;
    let days = 365 * past + past / 4 - past / 100 + past / 400 - 719_162
        + (1..month).map(length).sum::<u64>()
        + (day - 1);
    Ok(days * 86_400 + hour * 3600 + minute * 60 + second)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn lengths_are_minimal_and_inside_the_input() {
        for refused in [
            &b"\x30\x80\0\0"[..],
            b"\x30\x81\x7f",
            b"\x30\x81\x01\0",
            b"\x30\x82\0\x80",
            b"\x30\x83\0\x01\0",
            b"\x1f\0",
            b"\x30",
            b"",
        ] {
            assert_eq!(
                Reader::new(refused).any().map(|_| ()).unwrap_err(),
                Error::Encoding,
                "{refused:x?}"
            );
        }
        for (head, length) in [
            (&[0x30, 0x7f][..], 127),
            (&[0x30, 0x81, 0x80], 128),
            (&[0x30, 0x81, 0xff], 255),
            (&[0x30, 0x82, 1, 0], 256),
        ] {
            let mut bytes = head.to_vec();
            bytes.resize(head.len() + length, 0xa5);
            for cut in 0..bytes.len() {
                assert!(Reader::new(&bytes[..cut]).any().is_err(), "{length} {cut}");
            }
            bytes.push(7);
            let mut reader = Reader::new(&bytes);
            let element = reader.element(SEQUENCE).unwrap();
            assert_eq!(element.value.len(), length);
            assert_eq!(element.encoded.len(), head.len() + length);
            assert_eq!(reader.end(), Err(Error::Encoding));
        }
    }

    #[test]
    fn small_values_hold_their_der_rules() {
        assert_eq!(bit_string(&[7, 0x80]), Ok((&[0x80][..], 7)));
        for refused in [&[][..], &[0], &[8, 0], &[1, 1]] {
            assert_eq!(bit_string(refused), Err(Error::Encoding));
        }
        assert_eq!(octets(&[0, 1]), Ok(&[1][..]));
        assert_eq!(octets(&[1, 2]), Err(Error::Encoding));
        for taken in [&[0][..], &[0x7f], &[0, 0x80], &[0xff], &[0xff, 0x7f]] {
            assert_eq!(integer(taken), Ok(taken));
        }
        for refused in [&[][..], &[0, 0x7f], &[0xff, 0x80]] {
            assert_eq!(integer(refused), Err(Error::Encoding));
        }
        assert_eq!(boolean(&[0xff]), Ok(true));
        assert_eq!(boolean(&[0]), Ok(false));
        for refused in [&[][..], &[1], &[0xff, 0xff]] {
            assert_eq!(boolean(refused), Err(Error::Encoding));
        }
        for taken in [&[0][..], &[0x2a], &[0x81, 0], &[0x2a, 0x81, 1]] {
            assert_eq!(oid(taken), Ok(taken));
        }
        for refused in [&[][..], &[0x80, 0], &[0x2a, 0x80, 1], &[0x2a, 0x81]] {
            assert_eq!(oid(refused), Err(Error::Encoding));
        }
    }

    #[test]
    fn times() {
        let read = |tag, value| {
            time(Element {
                tag,
                encoded: &[],
                value,
            })
        };
        for (tag, value, seconds) in [
            (UTC_TIME, &b"700101000000Z"[..], 0),
            (UTC_TIME, b"000229000000Z", 951_782_400),
            (UTC_TIME, b"491231235959Z", 2_524_607_999),
            (GENERALIZED_TIME, b"20500101000000Z", 2_524_608_000),
            (GENERALIZED_TIME, b"99991231235959Z", 253_402_300_799),
        ] {
            assert_eq!(read(tag, value), Ok(seconds), "{value:?}");
        }
        for (tag, value) in [
            (UTC_TIME, &b"500101000000Z"[..]),
            (UTC_TIME, b"700101000000"),
            (UTC_TIME, b"250229000000Z"),
            (UTC_TIME, b"250101240000Z"),
            (UTC_TIME, b"250101006000Z"),
            (UTC_TIME, b"250101000060Z"),
            (UTC_TIME, b"251301000000Z"),
            (UTC_TIME, b"250001000000Z"),
            (UTC_TIME, b"250100000000Z"),
            (UTC_TIME, b"250431000000Z"),
            (UTC_TIME, b"250101000000+"),
            (UTC_TIME, b"2x0101000000Z"),
            (UTC_TIME, b"2501010000Z"),
            (GENERALIZED_TIME, b"21000229000000Z"),
            (GENERALIZED_TIME, b"20260101000000.0Z"),
            (GENERALIZED_TIME, b"250101000000Z"),
            (GENERALIZED_TIME, b"19691231235959Z"),
            (0x16, b"250101000000Z"),
        ] {
            assert_eq!(read(tag, value), Err(Error::Encoding), "{value:?}");
        }
    }
}
