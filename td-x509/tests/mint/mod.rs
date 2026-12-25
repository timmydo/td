//! Certificates made for a test, right in everything the test does not set
//! wrong. Keys are fixed: number `n` is always the same P-256 key.
use td_primitives::ec::p256::SecretKey;

pub const ECDSA_SHA256: &[u8] = b"\x06\x08\x2a\x86\x48\xce\x3d\x04\x03\x02";

pub fn tlv(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
    let body = parts.concat();
    let mut out = vec![tag];
    match body.len() {
        short @ 0..=0x7f => out.push(short as u8),
        long @ 0x80..=0xff => out.extend([0x81, long as u8]),
        long => out.extend([0x82, (long >> 8) as u8, long as u8]),
    }
    out.extend(body);
    out
}

pub fn key(n: u8) -> SecretKey {
    SecretKey::from_bytes(&[n; 32]).unwrap()
}

/// A P-256 SubjectPublicKeyInfo's contents.
pub fn p256(point: &[u8]) -> Vec<u8> {
    let curve = b"\x06\x07\x2a\x86\x48\xce\x3d\x02\x01\x06\x08\x2a\x86\x48\xce\x3d\x03\x01\x07";
    [tlv(0x30, &[curve]), tlv(3, &[&[0], point])].concat()
}

/// An RSA one, of a modulus with all its bits set.
pub fn rsa(bytes: usize) -> Vec<u8> {
    let modulus = tlv(2, &[&[0], &vec![0xff; bytes]]);
    let key = tlv(0x30, &[&modulus, b"\x02\x03\x01\0\x01"]);
    let algorithm = b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x01\x05\0";
    [tlv(0x30, &[algorithm]), tlv(3, &[&[0], &key])].concat()
}

/// A Name's contents: one common name.
pub fn name(text: &str) -> Vec<u8> {
    rdn(b"\x55\x04\x03", text)
}

/// One RDN of one attribute.
pub fn rdn(attribute: &[u8], text: &str) -> Vec<u8> {
    let pair = tlv(
        0x30,
        &[&tlv(6, &[attribute]), &tlv(0x0c, &[text.as_bytes()])],
    );
    tlv(0x31, &[&pair])
}

pub fn extension(id: u8, critical: bool, value: &[u8]) -> Vec<u8> {
    let critical: &[u8] = if critical { b"\x01\x01\xff" } else { b"" };
    tlv(
        0x30,
        &[&tlv(6, &[&[0x55, 0x1d, id]]), critical, &tlv(4, &[value])],
    )
}

pub fn authority(path_length: Option<u8>) -> Vec<u8> {
    let length = path_length.map_or(vec![], |length| tlv(2, &[&[length]]));
    extension(0x13, true, &tlv(0x30, &[b"\x01\x01\xff", &length]))
}

/// Unused bit count, then the bits.
pub fn key_usage(bits: &[u8]) -> Vec<u8> {
    extension(0x0f, true, &tlv(3, &[bits]))
}

/// The last arcs of `id-kp`: 1 serves, 2 is a client, and 0 stands for
/// `anyExtendedKeyUsage`.
pub fn extended_usage(purposes: &[u8]) -> Vec<u8> {
    let ids: Vec<u8> = purposes
        .iter()
        .flat_map(|purpose| match purpose {
            0 => tlv(6, &[b"\x55\x1d\x25\x00"]),
            other => tlv(6, &[b"\x2b\x06\x01\x05\x05\x07\x03", &[*other]]),
        })
        .collect();
    extension(0x25, false, &tlv(0x30, &[&ids]))
}

pub fn dns(name: &str) -> Vec<u8> {
    tlv(0x82, &[name.as_bytes()])
}

pub fn ip(octets: &[u8]) -> Vec<u8> {
    tlv(0x87, &[octets])
}

/// A directoryName around a Name's contents.
pub fn directory(name: &[u8]) -> Vec<u8> {
    tlv(0xa4, &[&tlv(0x30, &[name])])
}

pub fn alternative_names(names: &[Vec<u8>]) -> Vec<u8> {
    extension(0x11, false, &tlv(0x30, &[&names.concat()]))
}

pub fn constraints(permitted: &[Vec<u8>], excluded: &[Vec<u8>]) -> Vec<u8> {
    let list = |tag, bases: &[Vec<u8>]| {
        let subtrees: Vec<u8> = bases.iter().flat_map(|base| tlv(0x30, &[base])).collect();
        if bases.is_empty() {
            vec![]
        } else {
            tlv(tag, &[&subtrees])
        }
    };
    let value = tlv(0x30, &[&list(0xa0, permitted), &list(0xa1, excluded)]);
    extension(0x1e, true, &value)
}

/// Fields as they will be encoded; `version`, `serial` and the tails are whole
/// elements, and names are contents.
#[derive(Clone)]
pub struct Cert {
    pub version: Vec<u8>,
    pub serial: Vec<u8>,
    pub issuer: Vec<u8>,
    pub not_before: (u8, &'static str),
    pub not_after: (u8, &'static str),
    pub subject: Vec<u8>,
    pub key: u8,
    /// A SubjectPublicKeyInfo's contents, in place of `key`'s.
    pub public: Option<Vec<u8>>,
    pub extensions: Vec<Vec<u8>>,
    pub body_tail: Vec<u8>,
    pub outer_algorithm: Vec<u8>,
    pub tail: Vec<u8>,
    pub signer: u8,
}

impl Cert {
    fn new(subject: &str, key: u8, issuer: &str, signer: u8) -> Self {
        Self {
            version: tlv(0xa0, &[b"\x02\x01\x02"]),
            serial: tlv(2, &[&[1, key]]),
            issuer: name(issuer),
            not_before: (0x17, "200101000000Z"),
            not_after: (0x17, "491231235959Z"),
            subject: name(subject),
            key,
            public: None,
            extensions: vec![],
            body_tail: vec![],
            outer_algorithm: ECDSA_SHA256.to_vec(),
            tail: vec![],
            signer,
        }
    }

    pub fn leaf(issuer: &str, signer: u8) -> Self {
        Self {
            extensions: vec![alternative_names(&[dns("host.example")])],
            ..Self::new("leaf", 1, issuer, signer)
        }
    }

    pub fn authority(subject: &str, key: u8, issuer: &str, signer: u8) -> Self {
        Self {
            extensions: vec![authority(None), key_usage(&[1, 0x06])],
            ..Self::new(subject, key, issuer, signer)
        }
    }

    pub fn with(mut self, extension: Vec<u8>) -> Self {
        self.extensions.push(extension);
        self
    }

    pub fn der(&self) -> Vec<u8> {
        let algorithm = tlv(0x30, &[ECDSA_SHA256]);
        let validity = [self.not_before, self.not_after]
            .map(|(tag, text)| tlv(tag, &[text.as_bytes()]))
            .concat();
        let public = self
            .public
            .clone()
            .unwrap_or_else(|| p256(&key(self.key).public_key().unwrap()));
        let extensions = if self.extensions.is_empty() {
            vec![]
        } else {
            tlv(0xa3, &[&tlv(0x30, &[&self.extensions.concat()])])
        };
        let body = tlv(
            0x30,
            &[
                &self.version,
                &self.serial,
                &algorithm,
                &tlv(0x30, &[&self.issuer]),
                &tlv(0x30, &[&validity]),
                &tlv(0x30, &[&self.subject]),
                &tlv(0x30, &[&public]),
                &extensions,
                &self.body_tail,
            ],
        );
        let signature = key(self.signer).sign_sha256(&body).unwrap();
        tlv(
            0x30,
            &[
                &body,
                &tlv(0x30, &[&self.outer_algorithm]),
                &tlv(3, &[&[0], &signature]),
                &self.tail,
            ],
        )
    }
}
