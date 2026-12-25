//! Keys and certificates made for one run: td's own through the mint of
//! td-x509's tests, the other kinds by OpenSSL.
use crate::mint::{self, tlv, Cert};
use crate::process;
use std::path::Path;

/// Files of one certified key, in OpenSSL's form and named as it is told.
#[derive(Clone)]
pub struct Shown {
    pub certificate: String,
    pub key: String,
    /// The issuers to send with it.
    pub chain: Option<String>,
    /// The root of it, in PEM on disk and in DER here.
    pub root_file: String,
    pub root: Vec<u8>,
}

pub fn pem(label: &str, der: &[u8]) -> String {
    let text = td_encoding::base64(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    let mut rest = text.as_str();
    while !rest.is_empty() {
        let (line, more) = rest.split_at_checked(64).unwrap_or((rest, ""));
        out.push_str(line);
        out.push('\n');
        rest = more;
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

/// Everything of this label, in order.
pub fn from_pem(text: &str, label: &str) -> Result<Vec<Vec<u8>>, String> {
    let begin = format!("-----BEGIN {label}-----");
    let parts = text.split(&begin).skip(1).map(|part| {
        let body: String = part
            .lines()
            .take_while(|line| !line.starts_with("-----END"))
            .collect();
        td_encoding::from_base64(&body).ok_or_else(|| format!("a {label} that is not PEM"))
    });
    match parts.collect::<Result<Vec<_>, _>>()? {
        none if none.is_empty() => Err(format!("no {label}")),
        found => Ok(found),
    }
}

fn write(dir: &Path, name: &str, text: &str) -> Result<String, String> {
    std::fs::write(dir.join(name), text).map_err(|e| format!("write {name}: {e}"))?;
    Ok(name.to_string())
}

/// Key `n` of the mint as PKCS#8 (RFC 5958, RFC 5915).
fn private_key(n: u8) -> Result<Vec<u8>, String> {
    let public = mint::key(n).public_key().map_err(|_| "a key without one")?;
    let key = tlv(
        0x30,
        &[
            b"\x02\x01\x01",
            &tlv(4, &[&[n; 32]]),
            &tlv(0xa1, &[&tlv(3, &[&[0], &public])]),
        ],
    );
    let algorithm = b"\x06\x07\x2a\x86\x48\xce\x3d\x02\x01\x06\x08\x2a\x86\x48\xce\x3d\x03\x01\x07";
    Ok(tlv(
        0x30,
        &[b"\x02\x01\0", &tlv(0x30, &[algorithm]), &tlv(4, &[&key])],
    ))
}

/// The leaf's key in every chain of the mint's.
pub const LEAF_KEY: u8 = 1;

/// A chain from the leaf up, and the root that is not sent with it.
#[derive(Clone)]
pub struct Minted {
    pub sent: Vec<Vec<u8>>,
    pub root: Vec<u8>,
}

impl Minted {
    pub fn with(leaf: Cert) -> Self {
        Self {
            sent: vec![leaf.der(), Cert::authority("middle", 8, "root", 9).der()],
            root: Cert::authority("root", 9, "root", 9).der(),
        }
    }

    pub fn good() -> Self {
        Self::with(Cert::leaf("middle", 8))
    }

    pub fn expired() -> Self {
        Self::with(Cert {
            not_after: (0x17, "250101000000Z"),
            ..Cert::leaf("middle", 8)
        })
    }

    /// Its leaf is not signed by the issuer it names.
    pub fn missigned() -> Self {
        Self::with(Cert::leaf("middle", 7))
    }

    /// Right in itself, under a root that the other side does not know.
    pub fn stranger() -> Self {
        Self {
            root: Cert::authority("another root", 5, "another root", 5).der(),
            ..Self::good()
        }
    }

    /// The root known has the name of the real one and another key.
    pub fn namesake() -> Self {
        Self {
            root: Cert::authority("root", 5, "root", 5).der(),
            ..Self::good()
        }
    }

    /// `count` certificates of almost `size` bytes each.
    pub fn long(count: u8, size: usize) -> Self {
        // An extension nobody knows, which no one has to.
        let padding = || mint::extension(120, false, &vec![0; size.saturating_sub(500)]);
        let name = |n: u8| format!("issuer {n}");
        let mut sent = vec![Cert::leaf(&name(1), 11).with(padding()).der()];
        for n in 1..count {
            let cert = Cert::authority(&name(n), 10 + n, &name(n + 1), 11 + n);
            sent.push(cert.with(padding()).der());
        }
        Self {
            root: Cert::authority(&name(count), 10 + count, &name(count), 10 + count).der(),
            sent,
        }
    }

    /// As td's server takes it.
    pub fn joined(&self) -> Vec<u8> {
        self.sent.concat()
    }

    /// As files called `name`.
    pub fn write(&self, dir: &Path, name: &str) -> Result<Shown, String> {
        let (leaf, issuers) = self.sent.split_first().ok_or("a chain of nothing")?;
        let issuers: String = issuers.iter().map(|der| pem("CERTIFICATE", der)).collect();
        let key = pem("PRIVATE KEY", &private_key(LEAF_KEY)?);
        let root_file = format!("{name}-root.pem");
        Ok(Shown {
            certificate: write(dir, &format!("{name}.pem"), &pem("CERTIFICATE", leaf))?,
            key: write(dir, &format!("{name}-key.pem"), &key)?,
            chain: Some(write(dir, &format!("{name}-chain.pem"), &issuers)?),
            root_file: write(dir, &root_file, &pem("CERTIFICATE", &self.root))?,
            root: self.root.clone(),
        })
    }
}

/// A kind of key and signature that OpenSSL makes a root and a leaf with.
pub struct Kind {
    pub name: &'static str,
    generate: &'static [&'static str],
    /// How its certificates are signed.
    sign: &'static [&'static str],
    /// The scheme it signs a handshake of TLS 1.3 with.
    pub newer: &'static str,
    /// Those for TLS 1.2, where the curve does not say the hash, and RSA may
    /// still be PKCS#1 v1.5.
    pub older: &'static [&'static str],
    /// Whether TLS 1.2's suites count it as RSA.
    pub is_rsa: bool,
}

const RSA: &[&str] = &["-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048"];
const PSS: &[&str] = &["-sigopt", "rsa_padding_mode:pss"];
const SALT: &[&str] = &["-sigopt", "rsa_pss_saltlen:digest"];

const fn rsa(
    name: &'static str,
    sign: &'static [&'static str],
    newer: &'static str,
    older: &'static [&'static str],
) -> Kind {
    Kind {
        name,
        generate: RSA,
        sign,
        newer,
        older,
        is_rsa: true,
    }
}

const fn curve(
    name: &'static str,
    generate: &'static [&'static str],
    sign: &'static [&'static str],
    newer: &'static str,
    older: &'static [&'static str],
) -> Kind {
    Kind {
        name,
        generate,
        sign,
        newer,
        older,
        is_rsa: false,
    }
}

const PSS256: &str = "rsa_pss_rsae_sha256";
const PSS384: &str = "rsa_pss_rsae_sha384";
const PSS512: &str = "rsa_pss_rsae_sha512";
const EC256: &str = "ecdsa_secp256r1_sha256";
const EC384: &str = "ecdsa_secp384r1_sha384";
const EC512: &str = "ecdsa_secp521r1_sha512";

pub const KINDS: &[Kind] = &[
    rsa("rsa-sha256", &["-sha256"], PSS256, &["rsa_pkcs1_sha256"]),
    rsa("rsa-sha384", &["-sha384"], PSS384, &["rsa_pkcs1_sha384"]),
    rsa("rsa-sha512", &["-sha512"], PSS512, &["rsa_pkcs1_sha512"]),
    rsa("rsa-pss-sha256", &["-sha256", "pss"], PSS256, &[PSS256]),
    rsa("rsa-pss-sha384", &["-sha384", "pss"], PSS384, &[PSS384]),
    rsa("rsa-pss-sha512", &["-sha512", "pss"], PSS512, &[PSS512]),
    Kind {
        generate: &["-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:4096"],
        ..rsa("rsa-4096", &["-sha256"], PSS256, &["rsa_pkcs1_sha256"])
    },
    curve(
        "p256",
        &["-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256"],
        &["-sha256"],
        EC256,
        &[EC256, EC384, EC512],
    ),
    curve(
        "p384",
        &["-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-384"],
        &["-sha384"],
        EC384,
        &[EC256, EC384, EC512],
    ),
    curve(
        "p521",
        &["-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-521"],
        &["-sha512"],
        EC512,
        &[EC512],
    ),
    curve(
        "ed25519",
        &["-algorithm", "ED25519"],
        &[],
        "ed25519",
        &["ed25519"],
    ),
];

impl Kind {
    pub fn make(&self, openssl: &Path, dir: &Path) -> Result<Shown, String> {
        let file = |what: &str| format!("{}-{what}.pem", self.name);
        let (root_key, key) = (file("root-key"), file("key"));
        let (root, certificate) = (file("root"), file("leaf"));
        for out in [&root_key, &key] {
            let mut args = vec!["genpkey"];
            args.extend(self.generate);
            args.extend(["-out", out]);
            process::run(openssl, dir, &args)?;
        }
        // Not the name of another kind's, or OpenSSL may send that one too.
        let issuer = format!("/CN=root of {}", self.name);
        let sign: Vec<&str> = self
            .sign
            .iter()
            .flat_map(|arg| match *arg {
                "pss" => [PSS, SALT].concat(),
                other => vec![other],
            })
            .collect();
        let common = ["req", "-x509", "-new", "-days", "3650"];
        let mut args = common.to_vec();
        args.extend(["-key", &root_key, "-subj", &issuer, "-out", &root]);
        args.extend(["-addext", "basicConstraints=critical,CA:TRUE"]);
        args.extend(["-addext", "keyUsage=critical,keyCertSign"]);
        args.extend(&sign);
        process::run(openssl, dir, &args)?;
        let mut args = common.to_vec();
        args.extend(["-CA", &root, "-CAkey", &root_key]);
        args.extend(["-key", &key, "-subj", "/CN=leaf", "-out", &certificate]);
        args.extend(["-addext", "basicConstraints=critical,CA:FALSE"]);
        args.extend(["-addext", "subjectAltName=DNS:host.example"]);
        args.extend(&sign);
        process::run(openssl, dir, &args)?;
        let text = std::fs::read_to_string(dir.join(&root)).map_err(|e| format!("{root}: {e}"))?;
        Ok(Shown {
            certificate,
            key,
            chain: None,
            root_file: root,
            root: from_pem(&text, "CERTIFICATE")?.concat(),
        })
    }
}
