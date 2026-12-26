//! Paths, names and constraints through the public API.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

#[path = "mint/cases.rs"]
mod cases;
mod mint;

use cases::NOW;
use mint::*;
use std::collections::BTreeSet;
use td_x509::{
    public_roots, Anchor, Anchors, Chain, PublicKey, ServerName, VerifiedLeaf, X509Error as Error,
    MAX_CERTIFICATES,
};

/// AWS-LC's paths, valid from 2025 to 2035.
const CORPUS: &str = include_str!("../../td-crypto/src/fixtures/certificate_paths.txt");

fn verify<'a>(
    chain: &'a [Vec<u8>],
    anchors: &[Vec<u8>],
    server: Option<&str>,
    now: u64,
) -> Result<VerifiedLeaf<'a>, Error> {
    let kept = anchors.concat();
    let anchors: Vec<_> = anchors
        .iter()
        .map(|der| Anchor::from_certificate(der).unwrap())
        .collect();
    let chain = Chain::parse(chain.iter().map(Vec::as_slice))?;
    let judge = |anchors| match server {
        Some(name) => chain.verify_server(anchors, &ServerName::parse(name)?, now),
        None => chain.verify_client(anchors, now),
    };
    let judged = judge(Anchors::Listed(&anchors));
    // Kept as certificates, they are the same anchors.
    let again = judge(Anchors::Certificates(&kept));
    assert_eq!(
        again.map(|_| ()),
        judged.as_ref().map(|_| ()).map_err(|e| *e)
    );
    judged
}

/// Those that cannot be used are passed over by a search and told by `check`.
#[test]
fn kept_anchors() {
    let root = cases::root().der();
    let leaf = Cert::leaf("root", 9).der();
    let judge = |kept: &[&[u8]]| {
        let kept = kept.concat();
        let anchors = Anchors::Certificates(&kept);
        let name = ServerName::parse("host.example").unwrap();
        let judged = Chain::parse([&leaf[..]]).unwrap();
        let judged = judged.verify_server(anchors, &name, NOW).map(|_| ());
        (anchors.check(), judged)
    };
    let other = Cert::authority("other", 7, "other", 7).der();
    assert_eq!(judge(&[&root]), (Ok(()), Ok(())));
    assert_eq!(judge(&[&other, &root]), (Ok(()), Ok(())));
    assert_eq!(judge(&[&other]), (Ok(()), Err(Error::Untrusted)));
    assert_eq!(judge(&[]), (Ok(()), Err(Error::Untrusted)));
    let weak = Cert {
        public: Some(rsa(128)),
        ..cases::root()
    };
    let refused = Err(Error::Unsupported);
    assert_eq!(judge(&[&weak.der(), &root]), (refused, Ok(())));
    assert_eq!(judge(&[&root, &[0x30, 9]]), (Err(Error::Encoding), Ok(())));
    let lost = (Err(Error::Encoding), Err(Error::Untrusted));
    assert_eq!(judge(&[&[0x30, 0x80], &root]), lost);
    assert_eq!(judge(&[&root[..root.len() - 1]]), lost);
}

#[test]
fn every_case_is_judged_as_stated() {
    let mut wrong = vec![];
    for case in cases::cases() {
        let server = (!case.client).then_some(case.server);
        let judged = verify(&case.chain, &case.anchors, server, case.now).map(|_| ());
        if judged != case.expected {
            wrong.push((case.about, case.expected, judged));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn the_proof_holds_the_leafs_key() {
    let chain = [
        Cert::leaf("middle", 8).der(),
        Cert::authority("middle", 8, "root", 9).der(),
    ];
    let leaf = verify(&chain, &[cases::root().der()], Some("host.example"), NOW).unwrap();
    assert_eq!(
        leaf.public_key(),
        &PublicKey::P256(&key(1).public_key().unwrap())
    );
}

#[test]
fn certificates_are_counted() {
    let mut chain = vec![
        Cert::leaf("middle", 8).der(),
        Cert::authority("middle", 8, "root", 9).der(),
    ];
    chain.resize(MAX_CERTIFICATES, vec![0]);
    let anchors = [cases::root().der()];
    let judge = |chain: &[Vec<u8>]| verify(chain, &anchors, Some("host.example"), NOW).map(|_| ());
    // Those that do not parse are only absent, and so are those too many.
    assert_eq!(judge(&chain), Ok(()));
    chain.push(vec![0]);
    assert_eq!(judge(&chain), Ok(()));
    chain.swap(1, MAX_CERTIFICATES - 1);
    assert_eq!(judge(&chain), Ok(()));
    chain.swap(MAX_CERTIFICATES - 1, MAX_CERTIFICATES);
    assert_eq!(judge(&chain), Err(Error::Untrusted));
    assert_eq!(judge(&[]), Err(Error::Untrusted));
    assert_eq!(judge(&[vec![0]]), Err(Error::Encoding));
}

/// 256, whose last octet is 0. rustls-webpki reads no such length.
#[test]
fn a_path_length_of_two_octets() {
    let long = tlv(0x30, &[b"\x01\x01\xff\x02\x02\x01\0"]);
    let chain = [
        Cert::leaf("inner", 7).der(),
        Cert::authority("inner", 7, "middle", 8).der(),
        Cert {
            extensions: vec![extension(0x13, true, &long)],
            ..Cert::authority("middle", 8, "root", 9)
        }
        .der(),
    ];
    let judged = verify(&chain, &[cases::root().der()], Some("host.example"), NOW);
    assert_eq!(judged.map(|_| ()), Ok(()));
}

/// Seven CAs of one name that all vouch for each other: 7! orders.
#[test]
fn a_search_ends() {
    let mut chain = vec![Cert::leaf("loop", 2).der()];
    chain.extend((2..9).map(|n| Cert::authority("loop", n, "loop", n).der()));
    let judged = verify(&chain, &[cases::root().der()], Some("host.example"), NOW);
    assert_eq!(judged.map(|_| ()), Err(Error::Limit));
}

/// Three such CAs make 16 paths, and each costs a signature for every anchor
/// of the name with another key.
#[test]
fn signature_work_ends() {
    let mut chain = vec![Cert::leaf("loop", 2).der()];
    chain.extend((2..5).map(|n| Cert::authority("loop", n, "loop", n).der()));
    let judge = |anchors: u8| {
        let anchors: Vec<_> = (10..10 + anchors)
            .map(|n| Cert::authority("loop", n, "loop", n).der())
            .collect();
        verify(&chain, &anchors, Some("host.example"), NOW).map(|_| ())
    };
    assert_eq!(judge(1), Err(Error::Signature));
    assert_eq!(judge(2), Err(Error::Limit));
}

#[test]
fn constraint_work_ends() {
    let many: Vec<_> = (0..1000).map(|n| dns(&format!("a{n}.test"))).collect();
    let mut names = many.clone();
    names.push(dns("host.example"));
    let chain = [
        Cert {
            extensions: vec![alternative_names(&names)],
            ..Cert::leaf("middle", 8)
        }
        .der(),
        Cert::authority("middle", 8, "root", 9)
            .with(constraints(
                &[],
                &many.iter().map(|_| dns("b.test")).collect::<Vec<_>>(),
            ))
            .der(),
    ];
    let judged = verify(&chain, &[cases::root().der()], Some("host.example"), NOW);
    assert_eq!(judged.map(|_| ()), Err(Error::Limit));
}

#[test]
fn an_anchor_from_parts_is_the_same_anchor() {
    let der = cases::root().der();
    let whole = Anchor::from_certificate(&der).unwrap();
    let limited =
        |constraints, length| Anchor::from_parts(whole.subject(), whole.key(), constraints, length);
    let parts = |constraints| limited(constraints, None);
    let name = ServerName::parse("host.example").unwrap();
    let judge_chain = |chain: &[Vec<u8>], anchor| {
        let parsed = Chain::parse(chain.iter().map(Vec::as_slice)).unwrap();
        parsed
            .verify_server(Anchors::Listed(&[anchor]), &name, NOW)
            .map(|_| ())
    };
    let judge = |anchor| judge_chain(&[Cert::leaf("root", 9).der()], anchor);
    assert_eq!(judge(parts(None).unwrap()), Ok(()));
    assert_eq!(judge(limited(None, Some(0)).unwrap()), Ok(()));
    let longer = [
        Cert::leaf("middle", 8).der(),
        Cert::authority("middle", 8, "root", 9).der(),
    ];
    for (length, expected) in [
        (None, Ok(())),
        (Some(1), Ok(())),
        (Some(0), Err(Error::Usage)),
    ] {
        assert_eq!(
            judge_chain(&longer, limited(None, length).unwrap()),
            expected
        );
    }
    // webpki-roots' form: [0] { { "test" } }
    let test = tlv(0xa0, &[&tlv(0x30, &[&dns(".test")])]);
    assert_eq!(judge(parts(Some(&test)).unwrap()), Err(Error::Constraint));
    let example = tlv(0xa0, &[&tlv(0x30, &[&dns(".example")])]);
    assert_eq!(judge(parts(Some(&example)).unwrap()), Ok(()));
    assert!(parts(Some(&[])).is_err());
    assert!(Anchor::from_parts(&[], whole.key(), None, None).is_err());
    assert!(Anchor::from_parts(whole.subject(), &[], None, None).is_err());
}

/// Trusted for what it issued until a day, and for that no longer than a leaf
/// may live.
#[test]
fn an_anchor_distrusted_after_a_day() {
    let root = cases::root().der();
    let root = Anchor::from_certificate(&root).unwrap();
    let dated = |issued| Cert {
        not_before: (0x17, issued),
        ..Cert::leaf("root", 9)
    };
    // 2026-04-15's last second, and 2027-05-18's.
    let (last, end) = (1_776_297_599, 1_810_684_799);
    let judge = |leaf: Cert, now| {
        let leaf = leaf.der();
        let name = ServerName::parse("host.example").unwrap();
        Chain::parse([&leaf[..]])
            .unwrap()
            .verify_server(Anchors::Listed(&[root.distrusted_after(last)]), &name, now)
            .map(|_| ())
    };
    let untrusted = Err(Error::Untrusted);
    assert_eq!(judge(dated("260415235959Z"), last + 9), Ok(()));
    assert_eq!(judge(dated("260416000000Z"), last + 9), untrusted);
    assert_eq!(judge(dated("260415235959Z"), end), Ok(()));
    assert_eq!(judge(dated("260415235959Z"), end + 1), untrusted);
}

/// The public roots' list holds one to .tr, and to no address.
#[test]
fn a_constrained_public_root() {
    let list = include_str!("../../td-x509-limbo/src/roots.txt");
    let mut said = list
        .lines()
        .filter_map(|line| line.strip_prefix("constrain "));
    let constraints = unhex(said.next().unwrap().split_once(' ').unwrap().1);
    assert_eq!(said.next(), None);
    let root = cases::root().der();
    let root = Anchor::from_certificate(&root).unwrap();
    let root = Anchor::from_parts(root.subject(), root.key(), Some(&constraints), None).unwrap();
    let judge = |name: &str, entry| {
        let leaf = Cert {
            extensions: vec![alternative_names(&[entry])],
            ..Cert::leaf("root", 9)
        };
        let leaf = leaf.der();
        let chain = Chain::parse([&leaf[..]]).unwrap();
        let name = ServerName::parse(name).unwrap();
        chain
            .verify_server(Anchors::Listed(&[root]), &name, NOW)
            .map(|_| ())
    };
    let refused = Err(Error::Constraint);
    assert_eq!(judge("a.example.tr", dns("a.example.tr")), Ok(()));
    assert_eq!(judge("host.example", dns("host.example")), refused);
    assert_eq!(judge("192.0.2.7", ip(&[192, 0, 2, 7])), refused);
    let mut long = [0; 16];
    long[15] = 1;
    assert_eq!(judge("::1", ip(&long)), refused);
}

/// A leaf is not an anchor, nor is a CA that may not issue, nor one for mail
/// alone, nor one without a name.
#[test]
fn an_anchor_is_a_ca() {
    let refused = |cert: Cert| {
        Anchor::from_certificate(&cert.der())
            .map(|_| ())
            .unwrap_err()
    };
    assert_eq!(refused(Cert::leaf("root", 9)), Error::Usage);
    let silent = Cert {
        extensions: vec![authority(None), key_usage(&[1, 2])],
        ..cases::root()
    };
    assert_eq!(refused(silent), Error::Usage);
    let mail = cases::root().with(extended_usage(&[4]));
    assert_eq!(refused(mail), Error::Usage);
    let nameless = Cert {
        subject: vec![],
        ..cases::root()
    };
    assert_eq!(refused(nameless), Error::Encoding);
}

/// One a person names is what they say, whatever it says of itself.
#[test]
fn a_named_anchor_is_taken_at_its_name_and_key() {
    let root = cases::root;
    let bare = |extensions| Cert {
        extensions,
        ..root()
    };
    let first = Cert {
        version: vec![],
        ..bare(vec![])
    };
    let second = Cert {
        version: tlv(0xa0, &[b"\x02\x01\x01"]),
        body_tail: b"\x81\x02\x00\x07\x82\x02\x00\x07".to_vec(),
        ..bare(vec![])
    };
    let odd = Cert {
        serial: tlv(2, &[&[0x80; 24]]),
        not_after: (0x17, "never"),
        outer_algorithm: b"\x05\x00".to_vec(),
        ..root()
    };
    let explicit = extension(0x13, true, &tlv(0x30, &[b"\x01\x01\x00\x02\x01\x00"]));
    let untold = extension(0x63, true, b"?");
    let forms = [
        ("version 1", first),
        ("version 2 with unique identifiers", second),
        ("version 3 that says nothing", bare(vec![])),
        (
            "not for certificates",
            bare(vec![authority(None), key_usage(&[1, 2])]),
        ),
        ("an unknown critical extension", root().with(untold)),
        ("no CA", bare(vec![explicit])),
        ("a serial, dates and algorithms out of form", odd),
        ("any use", root().with(extended_usage(&[4, 0]))),
    ];
    for (about, form) in forms {
        let form = form.der();
        assert!(Anchor::from_certificate(&form).is_err(), "{about}");
        assert_eq!(under_named(&form, Cert::leaf("root", 9)), Ok(()), "{about}");
        let other = under_named(&form, Cert::leaf("root", 8));
        assert_eq!(other, Err(Error::Signature), "{about}");
    }
}

/// Its limits still hold, and one that cannot be read refuses it.
#[test]
fn a_named_anchor_keeps_its_limits() {
    let limits = [
        (extended_usage(&[2]), Error::Usage),
        (extended_usage(&[4]), Error::Usage),
        (constraints(&[dns("other.example")], &[]), Error::Constraint),
    ];
    for (limit, error) in limits {
        let root = Cert {
            extensions: vec![limit],
            ..cases::root()
        };
        let judged = under_named(&root.der(), Cert::leaf("root", 9));
        assert_eq!(judged, Err(error));
    }
    let last = Cert {
        extensions: vec![authority(Some(0))],
        ..cases::root()
    };
    let chain = [
        Cert::leaf("middle", 8).der(),
        Cert::authority("middle", 8, "root", 9).der(),
    ];
    let judged = Chain::parse(chain.iter().map(Vec::as_slice)).unwrap();
    let name = ServerName::parse("host.example").unwrap();
    let judged = judged.verify_server(Anchors::Certificates(&last.der()), &name, NOW);
    assert_eq!(judged.map(|_| ()), Err(Error::Usage));

    let names = constraints(&[dns("host.example")], &[]);
    let refused = [
        vec![extension(0x1e, true, b"\x30\x00")],
        vec![extension(0x25, false, b"\x30\x00")],
        vec![extension(0x13, true, b"\x30\x06\x01\x01\xff\x02\x01\xff")],
        vec![names.clone(), names],
        vec![extended_usage(&[1]), extended_usage(&[1])],
        vec![authority(Some(0)), authority(Some(0))],
        // Also where one or both set no length.
        vec![authority(None), authority(Some(0))],
        vec![authority(Some(0)), authority(None)],
        vec![authority(None), authority(None)],
    ];
    for extensions in refused {
        let root = Cert {
            extensions,
            ..cases::root()
        };
        let der = root.der();
        let read = Anchor::from_named(&der).map(|_| ());
        assert_eq!(read, Err(Error::Encoding));
    }
}

/// A server that signed its own certificate is its own authority once named,
/// also without a name of its own; one that says it is a CA is still no server.
#[test]
fn a_named_server_certificate_is_its_own_anchor() {
    let own = Cert {
        issuer: name("leaf"),
        signer: 1,
        ..Cert::leaf("", 1)
    };
    let nameless = Cert {
        issuer: vec![],
        subject: vec![],
        ..own.clone()
    };
    for own in [own.clone(), nameless] {
        assert_eq!(under_named(&own.der(), own), Ok(()));
    }
    let authority = own.with(authority(None));
    assert_eq!(under_named(&authority.der(), authority), Err(Error::Usage));
}

fn under_named(root: &[u8], leaf: Cert) -> Result<(), Error> {
    let leaf = leaf.der();
    let chain = Chain::parse([&leaf[..]])?;
    let name = ServerName::parse("host.example")?;
    let judge = |anchors| chain.verify_server(anchors, &name, NOW).map(|_| ());
    let anchors = [Anchor::from_named(root)?];
    let judged = judge(Anchors::Listed(&anchors));
    assert_eq!(judge(Anchors::Certificates(root)), judged);
    judged
}

/// Nor is one whose key verifies nothing: a point off its curve, an Ed25519
/// key of small order, and an RSA modulus of 1024 bits.
#[test]
fn an_anchor_has_a_key_of_use() {
    let mut point = key(9).public_key().unwrap();
    *point.last_mut().unwrap() ^= 1;
    let mut small = [0; 33];
    small[1] = 1;
    let ed25519 = [
        &tlv(0x30, &[b"\x06\x03\x2b\x65\x70"])[..],
        &tlv(3, &[&small]),
    ]
    .concat();
    for public in [p256(&point), ed25519, rsa(128)] {
        let cert = Cert {
            public: Some(public.clone()),
            ..cases::root()
        };
        let der = cert.der();
        let refused = |judged: Result<(), Error>| assert_eq!(judged, Err(Error::Unsupported));
        refused(Anchor::from_certificate(&der).map(|_| ()));
        refused(Anchor::from_named(&der).map(|_| ()));
        refused(Anchors::Certificates(&der).check());
        refused(Anchor::from_parts(&cert.subject, &public, None, None).map(|_| ()));
    }
}

fn unhex(text: &str) -> Vec<u8> {
    let digits = text.as_bytes().chunks(2);
    digits
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

/// AWS-LC's paths, one or two for every certificate algorithm td takes.
#[test]
fn every_algorithm_verifies_and_a_changed_signature_does_not() {
    let name = ServerName::parse("localhost").unwrap();
    let mut paths = 0;
    for line in CORPUS.lines() {
        let fields: Vec<_> = line.split(' ').collect();
        let ["PATH", about, root, leaf] = fields[..] else {
            continue;
        };
        let (root, mut leaf) = (unhex(root), unhex(leaf));
        let anchors = [Anchor::from_certificate(&root).unwrap()];
        let judge = |leaf: &[u8]| {
            let chain = Chain::parse([leaf])?;
            chain
                .verify_server(Anchors::Listed(&anchors), &name, NOW)
                .map(|_| ())
        };
        assert_eq!(judge(&leaf), Ok(()), "{about}");
        *leaf.last_mut().unwrap() ^= 1;
        assert_eq!(judge(&leaf), Err(Error::Signature), "{about}");
        paths += 1;
    }
    assert_eq!(paths, 20);
}

/// Each of them has a key td can use, and none is there twice.
#[test]
fn the_public_roots_are_anchors() {
    let roots: Vec<_> = public_roots().collect::<Result<_, _>>().unwrap();
    assert!(roots.len() > 100);
    for root in &roots {
        // As `public_roots` does not.
        Anchor::from_parts(root.subject(), root.key(), None, root.path_length()).unwrap();
    }
    let keys: BTreeSet<_> = roots.iter().map(Anchor::key).collect();
    assert_eq!(keys.len(), roots.len());
    let limited: Vec<_> = roots.iter().filter(|root| root.is_limited()).collect();
    assert_eq!(limited.len(), 1);
    let name = limited[0].subject();
    assert!(name.windows(7).any(|part| part == b"TUBITAK"));
    let dated = roots.iter().filter_map(Anchor::distrust_after).count();
    assert_eq!(dated, 3);
}
