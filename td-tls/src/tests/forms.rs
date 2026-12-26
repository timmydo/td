//! DESIGN.md's rules for what a wrong field is called, over every extension and
//! message there is a reader for.
use super::super::message::{self as said, Alpn, Certificates, Greeting, ServerHello};
use super::super::message_tls12 as older;
use super::super::suite::Version;
use super::super::Error;
use super::server::{self, Hello};
use super::{chain, extension, run};

const SESSION: [u8; 32] = [6; 32];
const VERSION: (u16, &[u8]) = (43, &[3, 4]);
/// All that td knows, whichever message they are of.
const KNOWN: &[u16] = &[0, 10, 11, 13, 16, 23, 41, 42, 43, 44, 45, 51, 0xff01];
/// The table of RFC 8446 4.2, row by row.
const TABLE: &[(u16, &str)] = &[
    (0, "CH, EE"),
    (1, "CH, EE"),
    (5, "CH, CR, CT"),
    (10, "CH, EE"),
    (13, "CH, CR"),
    (14, "CH, EE"),
    (15, "CH, EE"),
    (16, "CH, EE"),
    (18, "CH, CR, CT"),
    (19, "CH, EE"),
    (20, "CH, EE"),
    (21, "CH"),
    (51, "CH, SH, HRR"),
    (41, "CH, SH"),
    (45, "CH"),
    (42, "CH, EE, NST"),
    (44, "CH, HRR"),
    (43, "CH, SH, HRR"),
    (47, "CH, CR"),
    (48, "CR"),
    (49, "CH"),
    (50, "CH, CR"),
];
/// TLS 1.2's, a record's limit and one nobody has: in no message of TLS 1.3's.
const NOWHERE: &[u16] = &[11, 23, 0xff01, 35, 28, 0x4a4a];

fn list(extensions: Extensions<'_>) -> Vec<u8> {
    let each = extensions.iter();
    each.flat_map(|(kind, value)| extension(*kind, value))
        .collect()
}

/// A server's hello of either version, with these extensions.
fn hello(suite: u16, retry: bool, extensions: Extensions<'_>) -> Vec<u8> {
    let list = list(extensions);
    let mut random = vec![7; 32];
    if retry {
        random = vec![
            0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65,
            0xb8, 0x91, 0xc2, 0xa2, 0x11, 0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e, 0x09, 0xe2,
            0xc8, 0xa8, 0x33, 0x9c,
        ];
    }
    let session = if suite >> 8 == 0x13 {
        &SESSION[..]
    } else {
        &[]
    };
    let code = suite.to_be_bytes();
    [
        &[3, 3],
        &random[..],
        &run(1, session),
        &code,
        &[0],
        &run(2, &list),
    ]
    .concat()
}

type Extensions<'a> = &'a [(u16, &'a [u8])];
type Read = fn(Extensions<'_>) -> Result<(), Error>;

fn hello_tls13(extensions: Extensions<'_>) -> Result<(), Error> {
    ServerHello::parse(&hello(0x1303, false, extensions), &SESSION).map(|_| ())
}

fn retry(extensions: Extensions<'_>) -> Result<(), Error> {
    ServerHello::parse(&hello(0x1303, true, extensions), &SESSION).map(|_| ())
}

fn hello_tls12(extensions: Extensions<'_>) -> Result<(), Error> {
    let body = hello(0xcca9, false, extensions);
    older::ServerHello::parse(&body, &SESSION, true, Alpn::Http1).map(|_| ())
}

fn encrypted(extensions: Extensions<'_>) -> Result<(), Error> {
    let list = list(extensions);
    said::encrypted_extensions(&run(2, &list), true, Alpn::Http1).map(|_| ())
}

fn request(extensions: Extensions<'_>) -> Result<(), Error> {
    let list = list(extensions);
    said::certificate_request(&[&[0][..], &run(2, &list)].concat())
}

fn certificate(extensions: Extensions<'_>) -> Result<(), Error> {
    let list = list(extensions);
    let entry = [run(3, b"one"), run(2, &list)].concat();
    let body = [&[0][..], &run(3, &entry)].concat();
    Certificates::parse(&body, Version::Tls13).map(|_| ())
}

fn share() -> Vec<u8> {
    [&[0, 29][..], &run(2, &[9; 32])].concat()
}

/// A value cut anywhere, or with one byte more.
fn malformed(value: &[u8]) -> impl Iterator<Item = Vec<u8>> + '_ {
    let cut = (0..value.len()).map(|length| value[..length].to_vec());
    cut.chain([[value, &[0]].concat()])
}

/// What cannot be read is `Decode`, in every extension a server may send.
#[test]
fn a_servers_malformed_extensions() {
    let http1 = run(2, &run(1, b"http/1.1"));
    let share = share();
    let hello = [VERSION, (51, &share)];
    let asked: [(u16, &[u8]); 3] = [VERSION, (51, &[0, 23]), (44, &[0, 1, 7])];
    let common: [(u16, &[u8]); 3] = [(0, &[]), (10, &[0, 2, 0, 29]), (16, &http1)];
    let sound: [(u16, &[u8]); 3] = [(23, &[]), (0xff01, &[0]), (11, &[1, 0])];
    let older = [&sound[..], &common].concat();
    let messages: &[(Read, Extensions<'_>)] = &[
        (hello_tls13, &hello),
        (retry, &asked),
        (encrypted, &common),
        (request, &[(13, &[0, 2, 4, 3])]),
        (hello_tls12, &older),
    ];
    for (message, (read, extensions)) in messages.iter().enumerate() {
        assert_eq!(read(extensions), Ok(()), "{message}");
        for (at, (kind, value)) in extensions.iter().enumerate() {
            for value in malformed(value) {
                let mut extensions = extensions.to_vec();
                extensions[at] = (*kind, &value);
                let refused = read(&extensions);
                assert_eq!(refused, Err(Error::Decode), "{message} {kind} {value:x?}");
            }
        }
    }
}

/// One td knows is `Illegal` where the table does not have it. Where it does,
/// and wherever td does not know it, it was not offered: `Extension`. In
/// TLS 1.2, which has no such rule, all are the latter.
#[test]
fn a_servers_extensions_in_another_place() {
    let share = share();
    let hello = [VERSION, (51, &share)];
    let asked: [(u16, &[u8]); 2] = [VERSION, (51, &[0, 23])];
    // With what td reads there: it asked for that, or bears it.
    let messages: &[(&str, Read, Extensions<'_>, &[u16])] = &[
        ("SH", hello_tls13, &hello, &[43, 51]),
        ("HRR", retry, &asked, &[43, 51, 44]),
        ("EE", encrypted, &[], &[0, 10, 16]),
        ("CR", request, &[(13, &[0, 2, 4, 3])], &[13]),
        ("CT", certificate, &[], &[]),
    ];
    let rows = || {
        let nowhere = NOWHERE.iter().map(|kind| (*kind, ""));
        TABLE.iter().copied().chain(nowhere)
    };
    assert!(KNOWN.iter().all(|kind| rows().any(|row| row.0 == *kind)));
    for (message, read, extensions, own) in messages {
        for (kind, places) in rows().filter(|row| !own.contains(&row.0)) {
            let here = places.split(", ").any(|place| place == *message);
            let expected = match KNOWN.contains(&kind) {
                true if !here => Err(Error::Illegal),
                // Nothing answers a request's, so an unknown one is let by.
                false if *message == "CR" => Ok(()),
                _ => Err(Error::Extension),
            };
            let answer = read(&[*extensions, &[(kind, &[])]].concat());
            assert_eq!(answer, expected, "{message} {kind}");
        }
    }
    for (kind, _) in rows() {
        if ![0, 10, 11, 16, 23, 0xff01].contains(&kind) {
            let refused = hello_tls12(&[(23, &[]), (0xff01, &[0]), (kind, &[])]);
            assert_eq!(refused, Err(Error::Extension), "{kind}");
        }
    }
    // Each side's answer to a name and a protocol that were not offered.
    let list = run(2, &extension(0, &[]));
    let unnamed = said::encrypted_extensions(&list, false, Alpn::None);
    assert_eq!(unnamed, Err(Error::Extension));
}

/// What a version requires and is not there.
#[test]
fn a_missing_extension() {
    let share = share();
    assert_eq!(hello_tls13(&[VERSION]), Err(Error::Missing));
    assert_eq!(retry(&[(51, &[0, 23])]), Err(Error::Missing));
    assert_eq!(retry(&[VERSION]), Err(Error::Illegal));
    assert_eq!(request(&[]), Err(Error::Missing));
    assert_eq!(hello_tls12(&[(23, &[])]), Err(Error::Renegotiation));
    assert_eq!(hello_tls12(&[(0xff01, &[0])]), Err(Error::Unbound));
    assert_eq!(hello_tls13(&[VERSION, (51, &share)]), Ok(()));
    for (kind, tls13, tls12) in [
        (server::GROUPS, Error::Missing, Some(Error::Negotiation)),
        (server::SCHEMES, Error::Missing, Some(Error::Negotiation)),
        (server::SHARES, Error::Missing, None),
    ] {
        let mut hello = Hello::new();
        hello.remove(kind);
        let refused = Greeting::parse(&hello.body(), Version::Tls12).err();
        assert_eq!(refused, Some(tls13), "{kind}");
        hello.set(server::VERSIONS, run(1, &[3, 3]));
        let refused = Greeting::parse(&hello.body(), Version::Tls12).err();
        assert_eq!(refused, tls12, "{kind}");
    }
}

/// A list that cannot be read is that, whatever is wrong with what is in it.
#[test]
fn extensions_are_read_whole_before_they_are_judged() {
    let read = |list: &[u8]| said::encrypted_extensions(&run(2, list), true, Alpn::Http1).err();
    for (inside, error) in [
        (list(&[(0, &[]), (0, &[])]), Error::Illegal),
        (list(&[(9, &[])]), Error::Extension),
    ] {
        assert_eq!(read(&inside), Some(error));
        for tail in [&[0][..], &[0, 7], &[0, 7, 0, 1]] {
            assert_eq!(read(&[&inside[..], tail].concat()), Some(Error::Decode));
        }
    }
}

/// The same for a client's hello, whichever version it leads to.
#[test]
fn a_clients_malformed_extensions() {
    let ticket = [run(2, b"t"), vec![0; 4]].concat();
    let extensions = [
        (server::NAME, server::named(b"host.example")),
        (server::GROUPS, run(2, &[0, 29])),
        (server::SCHEMES, run(2, &[4, 3])),
        (server::ALPN, server::protocols(&[b"h2", b"http/1.1"])),
        (11, vec![1, 0]),
        (23, vec![]),
        (42, vec![]),
        (44, vec![0, 1, 7]),
        (45, vec![1, 1]),
        (0xff01, vec![0]),
        (server::SHARES, run(2, &share())),
        (server::VERSIONS, vec![]),
        (41, [run(2, &ticket), run(2, &run(1, &[7; 32]))].concat()),
    ];
    for versions in [&[3, 4, 3, 3][..], &[3, 3]] {
        let mut hello = Hello::new();
        hello.extensions = extensions.to_vec();
        let at = extensions.iter().position(|e| e.0 == server::VERSIONS);
        hello.extensions[at.unwrap()].1 = run(1, versions);
        // Each that td knows, so that none is passed over unread.
        assert!(KNOWN
            .iter()
            .all(|kind| extensions.iter().any(|e| e.0 == *kind)));
        let read = |hello: &Hello| Greeting::parse(&hello.body(), Version::Tls12).map(|_| ());
        assert_eq!(read(&hello), Ok(()));
        for at in 0..extensions.len() {
            let (kind, value) = hello.extensions[at].clone();
            for value in malformed(&value) {
                let mut hello = hello.clone();
                hello.extensions[at].1 = value.clone();
                let refused = read(&hello);
                assert_eq!(refused, Err(Error::Decode), "{kind} {value:x?}");
            }
        }
        hello.compression.clear();
        assert_eq!(read(&hello), Err(Error::Decode));
        hello.compression = vec![1];
        assert_eq!(read(&hello), Err(Error::Illegal));
    }
}

/// Every message without extensions, cut anywhere or with one byte more.
#[test]
fn malformed_messages() {
    let list = [run(3, &chain()[0]), vec![0, 0]].concat();
    let newer = [&[0][..], &run(3, &list)].concat();
    let older = run(3, &run(3, &chain()[0]));
    let exchange = [&[3, 0, 29][..], &run(1, &[9; 32]), &[4, 3], &run(2, b"sig")].concat();
    let asked = [run(1, &[1]), run(2, &[4, 3]), run(2, &run(2, b"name"))].concat();
    let verify = [&[4, 3][..], &run(2, b"sig")].concat();
    type Whole<'a> = (&'a [u8], fn(&[u8]) -> Result<(), Error>);
    let messages: &[Whole<'_>] = &[
        (&newer, |b| {
            Certificates::parse(b, Version::Tls13).map(|_| ())
        }),
        (&older, |b| {
            Certificates::parse(b, Version::Tls12).map(|_| ())
        }),
        (&exchange, |b| {
            older::ServerKeyExchange::parse(b).map(|_| ())
        }),
        (&run(1, &[9; 32]), |b| older::client_share(b).map(|_| ())),
        (&asked, older::certificate_request),
        (&verify, |b| said::certificate_verify(b).map(|_| ())),
    ];
    for (at, (whole, read)) in messages.iter().enumerate() {
        assert_eq!(read(whole), Ok(()), "{at}");
        for body in malformed(whole) {
            assert_eq!(read(&body), Err(Error::Decode), "{at} {body:x?}");
        }
    }
    // A share of nothing.
    let nothing = [&[3, 0, 29, 0, 4, 3][..], &run(2, b"sig")].concat();
    let read = older::ServerKeyExchange::parse(&nothing).err();
    assert_eq!(read, Some(Error::Decode));
    assert_eq!(older::client_share(&[0]), Err(Error::Decode));
    // Well formed, and of a curve that was not offered, or none.
    for start in [[3, 0, 25], [1, 0, 29]] {
        let other = [&start[..], &exchange[3..]].concat();
        let read = older::ServerKeyExchange::parse(&other).err();
        assert_eq!(read, Some(Error::Illegal));
    }
    // A protocol of no name, and one that was not offered.
    let protocol = said::chosen_protocol(&run(2, &run(1, b"")), Alpn::Http1);
    assert_eq!(protocol, Err(Error::Decode));
    let protocol = said::chosen_protocol(&run(2, &run(1, b"h2")), Alpn::Http1);
    assert_eq!(protocol, Err(Error::Illegal));
}
