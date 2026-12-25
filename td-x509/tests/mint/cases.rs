//! Paths and what td says of each. td-tls-provider's tests hold the same
//! table to rustls-webpki, but for the cases marked `strict`: td refuses
//! those and rustls-webpki takes them.
use super::mint::*;
use td_x509::X509Error as Error;

/// 2030-01-01, inside every default validity.
pub const NOW: u64 = 1_893_456_000;

pub struct Case {
    pub about: &'static str,
    /// Leaf first.
    pub chain: Vec<Vec<u8>>,
    pub anchors: Vec<Vec<u8>>,
    pub server: &'static str,
    pub now: u64,
    pub client: bool,
    pub expected: Result<(), Error>,
    pub strict: bool,
}

fn case(about: &'static str, chain: &[&Cert], expected: Result<(), Error>) -> Case {
    Case {
        about,
        chain: chain.iter().map(|cert| cert.der()).collect(),
        anchors: vec![root().der()],
        server: "host.example",
        now: NOW,
        client: false,
        expected,
        strict: false,
    }
}

impl Case {
    fn anchors(mut self, anchors: &[&Cert]) -> Self {
        self.anchors = anchors.iter().map(|cert| cert.der()).collect();
        self
    }

    fn at(mut self, now: u64) -> Self {
        self.now = now;
        self
    }

    fn server(mut self, server: &'static str) -> Self {
        self.server = server;
        self
    }

    fn client(mut self) -> Self {
        self.client = true;
        self
    }

    fn strict(mut self) -> Self {
        self.strict = true;
        self
    }
}

pub fn root() -> Cert {
    Cert::authority("root", 9, "root", 9)
}

fn middle() -> Cert {
    Cert::authority("middle", 8, "root", 9)
}

fn leaf() -> Cert {
    Cert::leaf("middle", 8)
}

fn named(names: &[Vec<u8>]) -> Cert {
    Cert {
        extensions: vec![alternative_names(names)],
        ..leaf()
    }
}

fn keyed(public: Vec<u8>) -> Cert {
    Cert {
        public: Some(public),
        ..leaf()
    }
}

/// A middle CA with these extensions in place of its own.
fn middle_with(extensions: &[Vec<u8>]) -> Cert {
    Cert {
        extensions: extensions.to_vec(),
        ..middle()
    }
}

fn limited(permitted: &[Vec<u8>], excluded: &[Vec<u8>]) -> Cert {
    middle().with(constraints(permitted, excluded))
}

pub fn cases() -> Vec<Case> {
    let mut all = vec![];
    paths(&mut all);
    usages(&mut all);
    names(&mut all);
    constrained(&mut all);
    all
}

fn paths(all: &mut Vec<Case>) {
    let stranger = Cert::authority("stranger", 7, "nobody", 7);
    // The same name and another key, as after a CA changes keys.
    let old_middle = Cert::authority("middle", 6, "root", 9);
    let forged = Cert {
        signer: 6,
        ..leaf()
    };
    let elsewhere = root().with(constraints(&[dns("test")], &[]));
    all.extend([
        case("through one CA", &[&leaf(), &middle()], Ok(())),
        case("straight from the root", &[&Cert::leaf("root", 9)], Ok(())),
        case(
            "others in any order, with strangers",
            &[&leaf(), &stranger, &root(), &middle()],
            Ok(()),
        ),
        case(
            "the first CA of the right name has another key",
            &[&leaf(), &old_middle, &middle()],
            Ok(()),
        ),
        case("no CA presented", &[&leaf()], Err(Error::Untrusted)),
        case("no anchors", &[&leaf(), &middle()], Err(Error::Untrusted)).anchors(&[]),
        case(
            "another anchor",
            &[&leaf(), &middle()],
            Err(Error::Untrusted),
        )
        .anchors(&[&Cert::authority("other", 5, "other", 5)]),
        case(
            "an anchor of the right name and the wrong key",
            &[&leaf(), &middle()],
            Err(Error::Signature),
        )
        .anchors(&[&Cert::authority("root", 5, "root", 5)]),
        case(
            "two failures, the more telling first",
            &[&leaf(), &middle()],
            Err(Error::Signature),
        )
        .anchors(&[&Cert::authority("root", 5, "root", 5), &elsewhere]),
        case(
            "two failures, the more telling last",
            &[&leaf(), &middle()],
            Err(Error::Signature),
        )
        .anchors(&[&elsewhere, &Cert::authority("root", 5, "root", 5)]),
        case(
            "signed by a key the CA does not hold",
            &[&forged, &middle()],
            Err(Error::Signature),
        ),
        case(
            "self-signed",
            &[&Cert::leaf("leaf", 1)],
            Err(Error::Untrusted),
        ),
        case("leaf expired", &[&leaf(), &middle()], Err(Error::Expired)).at(2_524_608_000),
        case(
            "the leaf's last second",
            &[
                &Cert {
                    not_after: (0x17, "291231235959Z"),
                    ..leaf()
                },
                &middle(),
            ],
            Ok(()),
        )
        .at(NOW - 1),
        case(
            "a second past it",
            &[
                &Cert {
                    not_after: (0x17, "291231235959Z"),
                    ..leaf()
                },
                &middle(),
            ],
            Err(Error::Expired),
        ),
        case(
            "the leaf's first second",
            &[
                &Cert {
                    not_before: (0x17, "300101000000Z"),
                    ..leaf()
                },
                &middle(),
            ],
            Ok(()),
        ),
        case(
            "leaf not yet valid",
            &[
                &Cert {
                    not_before: (0x17, "300101000001Z"),
                    ..leaf()
                },
                &middle(),
            ],
            Err(Error::NotYetValid),
        ),
        case(
            "CA expired",
            &[
                &leaf(),
                &Cert {
                    not_after: (0x17, "291231235959Z"),
                    ..middle()
                },
            ],
            Err(Error::Expired),
        ),
        case(
            "CA not yet valid",
            &[
                &leaf(),
                &Cert {
                    not_before: (0x17, "300101000001Z"),
                    ..middle()
                },
            ],
            Err(Error::NotYetValid),
        ),
        case(
            "an expired anchor is still an anchor",
            &[&leaf(), &middle()],
            Ok(()),
        )
        .anchors(&[&Cert {
            not_after: (0x17, "291231235959Z"),
            ..root()
        }]),
    ]);
}

fn usages(all: &mut Vec<Case>) {
    let deeper = |limit| {
        [
            Cert::leaf("inner", 7),
            Cert::authority("inner", 7, "middle", 8),
            middle_with(&[authority(limit), key_usage(&[1, 6])]),
        ]
    };
    let [bottom, inner, zero] = deeper(Some(0));
    let [_, _, one] = deeper(Some(1));
    let reissued = Cert::authority("middle", 7, "middle", 8);
    let for_servers = root().with(extended_usage(&[1]));
    let for_clients = root().with(extended_usage(&[2]));
    all.extend([
        case(
            "the CA is not one",
            &[&leaf(), &middle_with(&[])],
            Err(Error::Usage),
        ),
        case(
            "the CA's basic constraints say it is not one",
            &[
                &leaf(),
                &middle_with(&[extension(0x13, true, &tlv(0x30, &[]))]),
            ],
            Err(Error::Usage),
        ),
        case(
            "the CA may not sign certificates",
            &[
                &leaf(),
                &middle_with(&[authority(None), key_usage(&[1, 2])]),
            ],
            Err(Error::Usage),
        )
        .strict(),
        case(
            "the CA states no key usage",
            &[&leaf(), &middle_with(&[authority(None)])],
            Ok(()),
        ),
        case(
            "a leaf signs as a CA",
            &[
                &Cert::leaf("host", 7),
                &Cert {
                    subject: name("host"),
                    key: 7,
                    ..leaf()
                },
                &middle(),
            ],
            Err(Error::Usage),
        ),
        case(
            "the leaf is a CA",
            &[&leaf().with(authority(None)), &middle()],
            Err(Error::Usage),
        ),
        case(
            "the leaf's key is RSA",
            &[&keyed(rsa(256)), &middle()],
            Ok(()),
        ),
        case(
            "an RSA key too short",
            &[&keyed(rsa(255)), &middle()],
            Err(Error::Unsupported),
        )
        .strict(),
        case(
            "a key that is no point",
            &[&keyed(p256(&[4; 65])), &middle()],
            Err(Error::Unsupported),
        )
        .strict(),
        case(
            "the leaf may not sign",
            &[&leaf().with(key_usage(&[5, 0x20])), &middle()],
            Err(Error::Usage),
        )
        .strict(),
        case(
            "the leaf may sign",
            &[&leaf().with(key_usage(&[7, 0x80])), &middle()],
            Ok(()),
        ),
        case(
            "the leaf is for servers",
            &[&leaf().with(extended_usage(&[2, 1])), &middle()],
            Ok(()),
        ),
        case(
            "the leaf is for clients",
            &[&leaf().with(extended_usage(&[2])), &middle()],
            Err(Error::Usage),
        ),
        case(
            "the leaf is for anything",
            &[&leaf().with(extended_usage(&[0])), &middle()],
            Err(Error::Usage),
        ),
        case(
            "the CA is for mail",
            &[&leaf(), &middle().with(extended_usage(&[4]))],
            Err(Error::Usage),
        ),
        case(
            "the CA is for servers",
            &[&leaf(), &middle().with(extended_usage(&[1, 4]))],
            Ok(()),
        ),
        case(
            "a client's leaf",
            &[&leaf().with(extended_usage(&[2])), &middle()],
            Ok(()),
        )
        .client(),
        case(
            "a client with a server's leaf",
            &[&leaf().with(extended_usage(&[1])), &middle()],
            Err(Error::Usage),
        )
        .client(),
        case("a root for servers", &[&leaf(), &middle()], Ok(())).anchors(&[&for_servers]),
        case("a root for clients", &[&leaf(), &middle()], Ok(()))
            .anchors(&[&for_clients])
            .client(),
        case(
            "a client under a root for servers",
            &[&leaf(), &middle()],
            Err(Error::Usage),
        )
        .anchors(&[&for_servers])
        .client()
        .strict(),
        case(
            "a server under a root for clients",
            &[&leaf(), &middle()],
            Err(Error::Usage),
        )
        .anchors(&[&for_clients])
        .strict(),
        case("path length 1", &[&bottom, &inner, &one], Ok(())),
        case(
            "path length 0",
            &[&bottom, &inner, &zero],
            Err(Error::Usage),
        ),
        case(
            "path length 0 with nothing between",
            &[&leaf(), &zero],
            Ok(()),
        ),
        // Reported as the other path it tries, without `reissued`, fails.
        case(
            "path length counts a self-issued CA",
            &[&Cert::leaf("middle", 7), &reissued, &zero],
            Err(Error::Signature),
        ),
        case(
            "the anchor's path length",
            &[&leaf(), &middle()],
            Err(Error::Usage),
        )
        .anchors(&[&Cert {
            extensions: vec![authority(Some(0))],
            ..root()
        }])
        .strict(),
    ]);
}

fn names(all: &mut Vec<Case>) {
    let two = named(&[dns("other.example"), dns("*.wild.example")]);
    let address = named(&[ip(&[192, 0, 2, 7]), dns("host.example")]);
    let nameless = Cert {
        extensions: vec![],
        subject: name("host.example"),
        ..leaf()
    };
    let wrong = Err(Error::Name);
    all.extend([
        case("another name", &[&leaf(), &middle()], wrong).server("other.example"),
        case("case does not matter", &[&leaf(), &middle()], Ok(())).server("HOST.example"),
        case("a second name", &[&two, &middle()], Ok(())).server("a.wild.example"),
        case("a wildcard's parent", &[&two, &middle()], wrong).server("wild.example"),
        case("two labels under it", &[&two, &middle()], wrong).server("a.b.wild.example"),
        case(
            "the common name is not read",
            &[&nameless, &middle()],
            wrong,
        ),
        case("an address", &[&address, &middle()], Ok(())).server("192.0.2.7"),
        case("another address", &[&address, &middle()], wrong).server("192.0.2.8"),
        case(
            "an address as a DNS name",
            &[&named(&[dns("192.0.2.7")]), &middle()],
            wrong,
        )
        .server("192.0.2.7"),
        case(
            "a wildcard over one label",
            &[&named(&[dns("*.example")]), &middle()],
            wrong,
        ),
        case(
            "a wildcard inside a label",
            &[&named(&[dns("h*.example")]), &middle()],
            wrong,
        ),
    ]);
}

fn constrained(all: &mut Vec<Case>) {
    let refused = Err(Error::Constraint);
    let with_address = named(&[dns("host.example"), ip(&[192, 0, 2, 7])]);
    let with_wildcard = named(&[dns("host.example"), dns("*.b.example")]);
    let with_mail = named(&[dns("host.example"), tlv(0x81, &[b"a@host.example"])]);
    let net = |third| ip(&[192, 0, third, 0, 255, 255, 255, 0]);
    let org = [rdn(b"\x55\x04\x0a", "org"), name("leaf")].concat();
    let in_org = Cert {
        subject: org.clone(),
        ..leaf()
    };
    let bare = Cert {
        subject: vec![],
        ..leaf()
    };
    let base = directory(&rdn(b"\x55\x04\x0a", "org"));
    all.extend([
        case(
            "permitted",
            &[&leaf(), &limited(&[dns("example")], &[])],
            Ok(()),
        ),
        case(
            "one of two permitted",
            &[
                &leaf(),
                &limited(&[dns("a.test"), dns("host.example")], &[]),
            ],
            Ok(()),
        ),
        case(
            "outside the permitted",
            &[&leaf(), &limited(&[dns("ample")], &[])],
            refused,
        ),
        case(
            "excluded",
            &[&leaf(), &limited(&[], &[dns("example")])],
            refused,
        ),
        case(
            "permitted but excluded",
            &[&leaf(), &limited(&[dns("example")], &[dns("host.example")])],
            refused,
        ),
        case(
            "something else excluded",
            &[&leaf(), &limited(&[], &[dns("other.example")])],
            Ok(()),
        ),
        case(
            "a name not asked for is outside",
            &[
                &named(&[dns("host.example"), dns("a.test")]),
                &limited(&[dns("example")], &[]),
            ],
            refused,
        ),
        case(
            "a wildcard inside",
            &[&with_wildcard, &limited(&[dns("example")], &[])],
            Ok(()),
        ),
        case(
            "a wildcard that covers an excluded name",
            &[&with_wildcard, &limited(&[], &[dns("a.b.example")])],
            refused,
        ),
        case(
            "an address inside",
            &[&with_address, &limited(&[net(2)], &[])],
            Ok(()),
        ),
        case(
            "an address outside",
            &[&with_address, &limited(&[net(3)], &[])],
            refused,
        ),
        case(
            "an address excluded",
            &[&with_address, &limited(&[], &[net(2)])],
            refused,
        ),
        case(
            "only addresses are limited",
            &[&leaf(), &limited(&[net(3)], &[])],
            Ok(()),
        ),
        case(
            "a kind td does not compare, unused",
            &[&leaf(), &limited(&[tlv(0x81, &[b"example"])], &[])],
            Ok(()),
        ),
        case(
            "a kind td does not compare, used",
            &[&with_mail, &limited(&[tlv(0x81, &[b"host.example"])], &[])],
            refused,
        ),
        case(
            "a subject inside a permitted directory",
            &[&in_org, &limited(std::slice::from_ref(&base), &[])],
            refused,
        ),
        case(
            "a leaf with no subject under one",
            &[&bare, &limited(std::slice::from_ref(&base), &[])],
            refused,
        ),
        case(
            "any excluded directory",
            &[&leaf(), &limited(&[], &[base])],
            refused,
        ),
        case("the anchor's constraints", &[&leaf(), &middle()], refused)
            .anchors(&[&root().with(constraints(&[dns("test")], &[]))]),
        case(
            "constraints hold for a CA's own names",
            &[
                &Cert::leaf("inner", 7),
                &Cert::authority("inner", 7, "middle", 8)
                    .with(alternative_names(&[dns("ca.test")])),
                &limited(&[dns("example")], &[]),
            ],
            refused,
        ),
        case(
            "a CA two above the leaf",
            &[
                &Cert::leaf("inner", 7),
                &Cert::authority("inner", 7, "middle", 8),
                &limited(&[dns("test")], &[]),
            ],
            refused,
        ),
    ]);
}
