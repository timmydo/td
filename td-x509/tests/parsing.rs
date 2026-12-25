//! What a certificate may look like, and that damage to one is survived.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

#[allow(dead_code)]
mod mint;

use mint::*;
use td_x509::{Certificate, X509Error as Error, MAX_CERTIFICATE};

fn parse(cert: &Cert) -> Result<(), Error> {
    Certificate::parse(&cert.der()).map(|_| ())
}

fn leaf() -> Cert {
    Cert::leaf("root", 9)
}

#[test]
fn versions_and_fields() {
    assert_eq!(parse(&leaf()), Ok(()));
    let encoding = Err(Error::Encoding);
    let version = |version: &[u8]| Cert {
        version: version.to_vec(),
        ..leaf()
    };
    assert_eq!(parse(&version(b"")), Err(Error::Unsupported));
    for refused in [&b"\xa0\x03\x02\x01\x01"[..], b"\xa0\x03\x02\x01\x03"] {
        assert_eq!(parse(&version(refused)), Err(Error::Unsupported));
    }
    assert_eq!(parse(&version(b"\xa0\x04\x02\x02\x00\x02")), encoding);
    assert_eq!(
        parse(&version(b"\xa0\x06\x02\x01\x02\x02\x01\x02")),
        encoding
    );
    let serial = |bytes: &[u8]| Cert {
        serial: tlv(2, &[bytes]),
        ..leaf()
    };
    let longest = [&[0][..], &[0x80; 20]].concat();
    for taken in [&[0x7f; 20][..], &longest, &[0]] {
        assert_eq!(parse(&serial(taken)), Ok(()));
    }
    let longer = [&[0][..], &[0x80; 21]].concat();
    for refused in [&[1u8; 21][..], &longer, &[], &[0, 1], &[0x80]] {
        assert_eq!(parse(&serial(refused)), encoding);
    }
    let nameless = Cert {
        subject: vec![],
        ..leaf()
    };
    assert_eq!(parse(&nameless), Ok(()));
    assert_eq!(parse(&nameless.with(authority(None))), encoding);
    let limits = constraints(&[dns("example")], &[]);
    assert_eq!(parse(&leaf().with(limits.clone())), encoding);
    assert_eq!(parse(&leaf().with(limits).with(authority(None))), Ok(()));
    for other in [
        // SHA-384 outside, SHA-256 signed.
        Cert {
            outer_algorithm: b"\x06\x08\x2a\x86\x48\xce\x3d\x04\x03\x03".to_vec(),
            ..leaf()
        },
        // issuerUniqueID, out of place and obsolete.
        Cert {
            body_tail: b"\x81\x02\0\x01".to_vec(),
            ..leaf()
        },
        Cert {
            tail: b"\x05\0".to_vec(),
            ..leaf()
        },
        Cert {
            not_after: (0x18, "20491231235959.5Z"),
            ..leaf()
        },
    ] {
        assert_eq!(parse(&other), encoding);
    }
    let mut trailing = leaf().der();
    trailing.push(0);
    assert_eq!(
        Certificate::parse(&trailing).map(|_| ()).unwrap_err(),
        Error::Encoding
    );
}

#[test]
fn extensions() {
    let encoding = Err(Error::Encoding);
    let holding = |extension: Vec<u8>| parse(&leaf().with(extension));
    assert_eq!(holding(extension(0x63, false, b"anything")), Ok(()));
    assert_eq!(holding(extension(0x63, true, b"")), Err(Error::Unsupported));
    // certificatePolicies, which td does not evaluate.
    assert_eq!(
        holding(extension(0x20, true, b"0\0")),
        Err(Error::Unsupported)
    );
    let explicit_false = tlv(0x30, &[b"\x06\x03\x55\x1d\x63\x01\x01\0\x04\0"]);
    assert_eq!(holding(explicit_false), encoding);
    assert_eq!(holding(alternative_names(&[dns("b.example")])), encoding);
    let twice = leaf()
        .with(extension(0x63, false, b""))
        .with(extension(0x63, false, b""));
    assert_eq!(parse(&twice), encoding);

    for (id, value) in [
        // Basic constraints: explicit FALSE, a length without a CA, a
        // negative one, something after it, and nothing around it.
        (0x13, &b"\x30\x03\x01\x01\0"[..]),
        (0x13, b"\x30\x03\x02\x01\0"),
        (0x13, b"\x30\x06\x01\x01\xff\x02\x01\xff"),
        (0x13, b"\x30\x08\x01\x01\xff\x02\x01\0\x05\0"),
        (0x13, b"\x01\x01\xff"),
        // Key usage: no bits, zero bits kept, too many.
        (0x0f, b"\x03\x01\0"),
        (0x0f, b"\x03\x02\0\0"),
        (0x0f, b"\x03\x02\x04\x80"),
        (0x0f, b"\x03\x03\x06\x80\x40"),
        (0x0f, b"\x03\x04\0\x80\x80\x01"),
        // Extended key usage and alternative names: empty.
        (0x25, b"\x30\0"),
        (0x11, b"\x30\0"),
        (0x11, b"\x30\x05\x87\x03\x01\x02\x03"),
        // Name constraints: empty in each way, a minimum, a mask cut short,
        // eight octets with their mask, and three masks that are not ones and
        // then zeros.
        (0x1e, b"\x30\0"),
        (0x1e, b"\x30\x02\xa0\0"),
        (0x1e, b"\x30\x0a\xa0\x08\x30\x06\x82\x01a\x80\x01\x01"),
        (0x1e, b"\x30\x0a\xa0\x08\x30\x06\x87\x04\x0a\0\0\0"),
        (
            0x1e,
            b"\x30\x16\xa1\x14\x30\x12\x87\x10\x0a\0\0\0\0\0\0\0\xff\0\0\0\0\0\0\0",
        ),
        (
            0x1e,
            b"\x30\x0e\xa0\x0c\x30\x0a\x87\x08\x0a\0\0\0\xff\0\xff\0",
        ),
        (
            0x1e,
            b"\x30\x0e\xa1\x0c\x30\x0a\x87\x08\x0a\0\0\0\xff\xa0\0\0",
        ),
        (
            0x1e,
            b"\x30\x0e\xa1\x0c\x30\x0a\x87\x08\x0a\0\0\0\x7f\0\0\0",
        ),
        (0x1e, b"\x30\x07\xa0\x05\x30\x03\x82\x01*"),
    ] {
        // A CA's for name constraints, which a leaf may not have at all.
        let mut extensions = vec![extension(id, false, value)];
        if id == 0x1e {
            extensions.push(authority(None));
        }
        let bare = Cert {
            extensions,
            ..leaf()
        };
        assert_eq!(parse(&bare), encoding, "{id:x} {value:x?}");
    }

    let private = |n: u16| {
        let id = [0x2a, 0x81 + (n >> 7) as u8, (n & 0x7f) as u8];
        tlv(0x30, &[&tlv(6, &[&id]), &tlv(4, &[])])
    };
    let many = |count| Cert {
        extensions: (0..count).map(private).collect(),
        ..leaf()
    };
    assert_eq!(parse(&many(64)), Ok(()));
    assert_eq!(parse(&many(65)), Err(Error::Limit));
}

#[test]
fn size() {
    let filled = |length| parse(&leaf().with(extension(0x63, false, &vec![0; length])));
    assert_eq!(filled(MAX_CERTIFICATE - 1000), Ok(()));
    assert_eq!(filled(MAX_CERTIFICATE), Err(Error::Limit));
}

/// A CA with every extension td reads.
fn full() -> Vec<u8> {
    let org = rdn(b"\x55\x04\x0a", "org");
    Cert::authority("middle", 8, "root", 9)
        .with(extended_usage(&[1, 2]))
        .with(alternative_names(&[
            dns("*.b.example"),
            ip(&[1, 2, 3, 4]),
            directory(&org),
        ]))
        .with(constraints(
            &[dns("example"), directory(&org)],
            &[ip(&[0; 8])],
        ))
        .der()
}

#[test]
fn a_cut_certificate_is_refused() {
    let whole = full();
    for cut in 0..whole.len() {
        assert!(Certificate::parse(&whole[..cut]).is_err(), "{cut}");
    }
}

/// Every byte changed in every way: parsing returns, and what still parses is
/// caught by its signature, unless only the signature's own encoding changed.
#[test]
fn a_changed_certificate_does_not_verify() {
    let whole = full();
    let issuer = key(9).public_key().unwrap();
    let issuer = td_x509::PublicKey::P256(&issuer);
    assert_eq!(
        Certificate::parse(&whole).unwrap().check_signature(&issuer),
        Ok(())
    );
    let (mut parsed, mut bytes) = (0, whole.clone());
    for at in 0..whole.len() {
        for change in 1..=255u8 {
            bytes[at] = whole[at] ^ change;
            if let Ok(certificate) = Certificate::parse(&bytes) {
                parsed += 1;
                // A signature check is a millisecond, so one for each byte.
                if change == 1 {
                    assert!(
                        certificate.check_signature(&issuer).is_err(),
                        "{at} {change}"
                    );
                }
                let _ = certificate.public_key();
            }
        }
        bytes[at] = whole[at];
    }
    assert!(parsed > 1000, "{parsed}");
}

/// The sources name nothing of `std` or `alloc`, so they can be `no_std` when
/// td-primitives is.
#[test]
fn the_sources_use_core_alone() {
    let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    let mut files = 0;
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap();
        let shipped = text.split("#[cfg(test)]").next().unwrap();
        for word in [
            "std::", "alloc::", "Vec", "String", "Box", "format!", "vec!", "to_owned", "to_vec",
        ] {
            assert!(!shipped.contains(word), "{} has {word}", path.display());
        }
        files += 1;
    }
    assert!(files >= 8, "{files}");
}
