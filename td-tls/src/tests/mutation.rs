//! Every message parser over messages damaged at random, always the same way.
//! The handshakes in `client` and `server` are given damaged ones too.
use super::super::message::*;
use super::super::message_tls12;
use super::super::record;
use super::super::suite::Version;
use super::mutate::Mutator;
use super::{chain, extension, message, rounds, run};
use td_x509::DnsName;

/// Some seconds in all, with overflow checks on.
const MESSAGES: usize = rounds(2_000_000);

const SESSION: [u8; 32] = [6; 32];

fn client_hello() -> Vec<u8> {
    let name = run(2, &[&[0][..], &run(2, b"host.example")].concat());
    let shares = [&[0, 29], &run(2, &[9; 32])[..], &[0, 23], &run(2, &[4; 65])].concat();
    let extensions = [
        extension(0, &name),
        extension(43, &[4, 3, 4, 3, 3]),
        extension(10, &run(2, &[0, 29, 0, 23])),
        extension(13, &run(2, &[4, 3, 8, 4])),
        extension(
            16,
            &run(2, &[&run(1, b"h2")[..], &run(1, b"http/1.1")].concat()),
        ),
        extension(51, &run(2, &shares)),
    ];
    let suites = run(2, &[0x13, 1, 0x13, 2]);
    [
        &[3, 3][..],
        &[9; 32],
        &run(1, &SESSION),
        &suites,
        &[1, 0],
        &run(2, &extensions.concat()),
    ]
    .concat()
}

/// One of a client that has TLS 1.2 and no extension that says so.
fn older_client_hello() -> Vec<u8> {
    let extensions = [
        extension(10, &run(2, &[0, 29, 0, 23])),
        extension(13, &run(2, &[4, 3, 8, 4])),
        extension(23, &[]),
        extension(0xff01, &[0]),
        extension(11, &[1, 0]),
    ];
    [
        &[3, 3][..],
        &[9; 32],
        &[0],
        &run(2, &[0xc0, 0x2b, 0xcc, 0xa9]),
        &[1, 0],
        &run(2, &extensions.concat()),
    ]
    .concat()
}

/// What one reader of a server's or a client's messages makes of a body.
fn read(which: usize, body: &[u8]) -> bool {
    let both = Alpn::Http2OrHttp1;
    match which {
        0 | 11 => {
            let Ok(hello) = Greeting::parse(body, Version::Tls12) else {
                return false;
            };
            if hello.version == Version::Tls12 {
                let _ = (hello.is_sound(), hello.suite_tls12());
                assert!(!matches!(hello.group(), Ok((_, Some(_)))));
                let _ = hello.answered().named;
            }
            assert!(hello.session.len() <= 32);
            if let Asked::Name(name) = hello.asked {
                assert!(DnsName::parse(name).is_ok());
            }
            let (_, _) = (hello.suite(), hello.takes(0x0403));
            let _ = hello.protocol(both);
            if let Ok((_, Some(share))) = hello.group() {
                assert!(!share.is_empty());
            }
            true
        }
        1 | 2 => ServerHello::parse(body, &SESSION).is_ok(),
        3 => encrypted_extensions(body, true, both).is_ok(),
        4 => certificate_request(body).is_ok(),
        5 | 6 => {
            let version = [Version::Tls13, Version::Tls12][which - 5];
            Certificates::parse(body, version).is_ok_and(|mut all| {
                assert!(all.clone().count() > 0);
                all.all(|der| !der.is_empty())
            })
        }
        7 => certificate_verify(body).is_ok(),
        8 => message_tls12::ServerHello::parse(body, &[7; 32], true, both).is_ok(),
        9 => message_tls12::ServerKeyExchange::parse(body).is_ok_and(|exchange| {
            assert!(exchange.params.ends_with(exchange.share));
            body.starts_with(exchange.params) && body.ends_with(exchange.signature)
        }),
        _ => message_tls12::certificate_request(body).is_ok(),
    }
}

#[test]
fn damaged_messages_are_survived() {
    let answer = |random: &[u8], extensions: &[Vec<u8>]| {
        let fields = [&run(1, &SESSION)[..], &[0x13, 1, 0]].concat();
        let extensions = run(2, &extensions.concat());
        [&[3, 3], random, &fields, &extensions].concat()
    };
    let version = extension(43, &[3, 4]);
    let mut retry = [0; 64];
    let mut w = super::super::codec::Writer::new(&mut retry);
    let suite = super::super::suite::Suite::Aes128GcmSha256;
    let _ = super::super::message::retry(&mut w, &[], suite, super::super::exchange::Group::P256);
    let share = extension(51, &[&[0, 29][..], &run(2, &[9; 32])].concat());
    let entries: Vec<u8> = chain()
        .iter()
        .flat_map(|der| [run(3, der), vec![0, 0]].concat())
        .collect();
    let older = [
        extension(23, &[]),
        extension(0xff01, &[0]),
        extension(0, &[]),
        extension(11, &[1, 0]),
        extension(16, &run(2, &run(1, b"h2"))),
    ];
    let whole = [
        client_hello(),
        answer(&[7; 32], &[version.clone(), share]),
        answer(
            &retry[6..38],
            &[
                version,
                extension(51, &[0, 23]),
                extension(44, &run(2, b"a cookie")),
            ],
        ),
        run(
            2,
            &[
                extension(0, &[]),
                extension(10, &run(2, &[0, 29, 0, 23])),
                extension(16, &run(2, &run(1, b"h2"))),
            ]
            .concat(),
        ),
        [&[0][..], &run(2, &extension(13, &run(2, &[4, 3])))].concat(),
        [run(1, &[]), run(3, &entries)].concat(),
        run(
            3,
            &chain()
                .iter()
                .flat_map(|der| run(3, der))
                .collect::<Vec<_>>(),
        ),
        [&[4, 3][..], &run(2, &[1; 71])].concat(),
        [
            &[3, 3][..],
            &[7; 32],
            &run(1, &SESSION),
            &[0xcc, 0xa9, 0],
            &run(2, &older.concat()),
        ]
        .concat(),
        [
            &[3, 0, 29][..],
            &run(1, &[9; 32]),
            &[4, 3],
            &run(2, &[1; 71]),
        ]
        .concat(),
        [
            run(1, &[64]),
            run(2, &[4, 3, 8, 4]),
            run(2, &run(2, &[0x30, 0])),
        ]
        .concat(),
        older_client_hello(),
    ];
    let mut mutator = Mutator::new(0x7d53_0001);
    let mut parsed = [0; 12];
    let mut bytes = vec![];
    for (which, body) in whole.iter().enumerate() {
        assert!(read(which, body), "{which}");
    }
    for _ in 0..MESSAGES {
        let which = mutator.below(whole.len());
        bytes.clone_from(&whole[which]);
        let other = &whole[mutator.below(whole.len())];
        mutator.damage(&mut bytes, other);
        parsed[which] += usize::from(read(which, &bytes));
    }
    let each = MESSAGES / whole.len();
    assert!(parsed.iter().all(|count| *count > each / 200), "{parsed:?}");
}

/// The bytes a caller frames by, whatever they are.
#[test]
fn damaged_records_are_survived() {
    let mut whole = message(1, &client_hello());
    let head = [&[22, 3, 1][..], &(whole.len() as u16).to_be_bytes()].concat();
    whole.splice(0..0, head);
    let mut mutator = Mutator::new(0x7d54_0001);
    let mut bytes = vec![];
    for _ in 0..MESSAGES / 4 {
        bytes.clone_from(&whole);
        let cut = 1 + mutator.below(64);
        bytes.truncate(cut);
        mutator.damage(&mut bytes, &whole);
        if let Ok(Some(length)) = record::frame(&bytes) {
            assert!((record::HEADER..=record::MAX_RECORD).contains(&length));
        }
        let length = bytes.len();
        if let Ok((_, _, body)) = record::split(&mut bytes) {
            assert_eq!(body.len() + record::HEADER, length);
        }
    }
}
