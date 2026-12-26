//! The chains public servers really send, judged by td-x509 and by
//! rustls-webpki with the same roots, name and time (td-tls/DESIGN.md,
//! "Proof"). No chain is in the repository, and neither half is part of a
//! gate. By hand, with the test program a gate has built:
//!
//! ```text
//! TD_CHAINS=DIR site_chains-… --ignored --exact --nocapture collect
//! TD_CHAINS=DIR site_chains-… --ignored --exact --nocapture judge
//! ```
//!
//! `collect` connects once to every name in DIR/names.txt that has no file in
//! DIR/sites yet, by a plain handshake of Rustls's that trusts whatever it is
//! shown, and writes down what that was. It asks for no page. `judge` reads
//! those files and connects to nobody.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    dead_code
)]

extern crate self as td_x509;

#[path = "../../td-x509/src/lib.rs"]
mod mounted;

pub use mounted::*;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{verify_server_cert_signed_by_trust_anchor, verify_server_name};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{self, CertificateDer, Der, TrustAnchor, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

const AT_ONCE: usize = 4;
const PAUSE: Duration = Duration::from_secs(1);
const PATIENCE: Duration = Duration::from_secs(15);

/// Every kind td has arithmetic for: td-net's, and P-521 and compressed points.
/// What td-x509 takes no signature by is then still a difference.
static ALGORITHMS: WebPkiSupportedAlgorithms = {
    use rustls::SignatureScheme as Scheme;
    use td_tls_provider::verifiers::*;
    WebPkiSupportedAlgorithms {
        all: &[
            ECDSA_P256_SHA256,
            ECDSA_P256_SHA384,
            ECDSA_P256_SHA512,
            ECDSA_P384_SHA256,
            ECDSA_P384_SHA384,
            ECDSA_P384_SHA512,
            ECDSA_P521_SHA256,
            ECDSA_P521_SHA384,
            ECDSA_P521_SHA512,
            ED25519,
            RSA_PSS_SHA256,
            RSA_PSS_SHA384,
            RSA_PSS_SHA512,
            RSA_PKCS1_SHA256,
            RSA_PKCS1_SHA384,
            RSA_PKCS1_SHA512,
            RSA_PKCS1_SHA256_BARE,
            RSA_PKCS1_SHA384_BARE,
            RSA_PKCS1_SHA512_BARE,
        ],
        // TLS 1.2 takes any of a scheme's, TLS 1.3 the first alone.
        mapping: &[
            (
                Scheme::ECDSA_NISTP256_SHA256,
                &[ECDSA_P256_SHA256, ECDSA_P384_SHA256, ECDSA_P521_SHA256],
            ),
            (
                Scheme::ECDSA_NISTP384_SHA384,
                &[ECDSA_P384_SHA384, ECDSA_P256_SHA384, ECDSA_P521_SHA384],
            ),
            (
                Scheme::ECDSA_NISTP521_SHA512,
                &[ECDSA_P521_SHA512, ECDSA_P256_SHA512, ECDSA_P384_SHA512],
            ),
            (Scheme::ED25519, &[ED25519]),
            (Scheme::RSA_PSS_SHA256, &[RSA_PSS_SHA256]),
            (Scheme::RSA_PSS_SHA384, &[RSA_PSS_SHA384]),
            (Scheme::RSA_PSS_SHA512, &[RSA_PSS_SHA512]),
            (Scheme::RSA_PKCS1_SHA256, &[RSA_PKCS1_SHA256]),
            (Scheme::RSA_PKCS1_SHA384, &[RSA_PKCS1_SHA384]),
            (Scheme::RSA_PKCS1_SHA512, &[RSA_PKCS1_SHA512]),
        ],
    }
};

fn directory() -> PathBuf {
    std::env::var_os("TD_CHAINS")
        .unwrap_or_else(|| panic!("TD_CHAINS names no directory"))
        .into()
}

fn seconds() -> u64 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.unwrap().as_secs()
}

/// Takes any certificate, and keeps what came with it.
#[derive(Debug)]
struct Recorder {
    presented: Mutex<Vec<Vec<u8>>>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for Recorder {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        others: &[CertificateDer<'_>],
        _: &pki_types::ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let all = std::iter::once(leaf).chain(others);
        *self.presented.lock().unwrap() = all.map(|der| der.to_vec()).collect();
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        leaf: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, leaf, signed, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        leaf: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, leaf, signed, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// A socket that keeps what the server said.
struct Wire {
    stream: TcpStream,
    heard: Vec<u8>,
    until: Instant,
}

impl Read for Wire {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if Instant::now() > self.until {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let read = self.stream.read(buffer)?;
        self.heard.extend_from_slice(&buffer[..read]);
        Ok(read)
    }
}

impl Write for Wire {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// The first ServerHello's version and suite, and whether it has the extended
/// master secret, which Rustls does not tell.
fn server_hello(heard: &[u8]) -> Option<(u16, u16, bool)> {
    if heard.first() != Some(&22) || heard.get(5) != Some(&2) {
        return None;
    }
    // Its own length: other messages follow it.
    let length = heard.get(6..9)?.iter();
    let end = 9 + length.fold(0, |sum, byte| sum << 8 | usize::from(*byte));
    let heard = heard.get(..end)?;
    let two = |at: usize| Some(u16::from_be_bytes(heard.get(at..at + 2)?.try_into().ok()?));
    if end > 5 + usize::from(two(3)?) {
        return None;
    }
    let session = 5 + 4 + 2 + 32;
    let suite = session + 1 + usize::from(*heard.get(session)?);
    // One of TLS 1.2 with no extensions has no length of them either.
    let mut at = suite + 2 + 1 + 2;
    let (mut version, mut master) = (two(9)?, false);
    while at < end {
        match two(at)? {
            23 => master = true,
            43 => version = two(at + 4)?,
            _ => {}
        }
        at += 4 + usize::from(two(at + 2)?);
    }
    Some((version, two(suite)?, master))
}

struct Visit {
    presented: Vec<Vec<u8>>,
    heard: Vec<u8>,
    end: String,
}

fn address(site: &str) -> io::Result<SocketAddr> {
    let all: Vec<_> = (site, 443).to_socket_addrs()?.collect();
    let four = all.iter().find(|address| address.is_ipv4());
    let first = four.or(all.first()).copied();
    first.ok_or_else(|| io::ErrorKind::AddrNotAvailable.into())
}

/// One handshake, and `close_notify`. `Err` is a connection that was not one:
/// not a byte came back.
fn visit(site: &str) -> io::Result<Visit> {
    let recorder = Arc::new(Recorder {
        presented: Mutex::default(),
        algorithms: ALGORITHMS,
    });
    let config = ClientConfig::builder_with_provider(td_tls_provider::shared())
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(recorder.clone())
        .with_no_client_auth();
    let name = site.to_owned().try_into().map_err(io::Error::other)?;
    let mut tls = ClientConnection::new(Arc::new(config), name).map_err(io::Error::other)?;
    let stream = TcpStream::connect_timeout(&address(site)?, PATIENCE)?;
    stream.set_read_timeout(Some(PATIENCE))?;
    stream.set_write_timeout(Some(PATIENCE))?;
    let mut wire = Wire {
        stream,
        heard: vec![],
        until: Instant::now() + PATIENCE,
    };
    let mut end = Ok(());
    while end.is_ok() && tls.is_handshaking() {
        end = tls.complete_io(&mut wire).map(|_| ());
    }
    if let (Err(error), true) = (&end, wire.heard.is_empty()) {
        return Err(io::Error::new(error.kind(), error.to_string()));
    }
    tls.send_close_notify();
    while tls.wants_write() && tls.write_tls(&mut wire).is_ok() {}
    let presented = std::mem::take(&mut *recorder.presented.lock().unwrap());
    Ok(Visit {
        presented,
        heard: wire.heard,
        end: end.map_or_else(|error| error.to_string(), |()| "whole".into()),
    })
}

fn pem(der: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in der.chunks(48) {
        for three in line.chunks(3) {
            let octet = |at: usize| u32::from(three.get(at).copied().unwrap_or(0));
            let bits = octet(0) << 16 | octet(1) << 8 | octet(2);
            for at in 0..4 {
                let letter = LETTERS[(bits >> (18 - 6 * at) & 63) as usize];
                text.push(if at <= three.len() {
                    letter.into()
                } else {
                    '='
                });
            }
        }
        text.push('\n');
    }
    text + "-----END CERTIFICATE-----\n"
}

fn record(site: &str) -> String {
    let mut tries = 1;
    let mut visited = visit(site);
    if visited.is_err() {
        std::thread::sleep(PAUSE * 5);
        tries = 2;
        visited = visit(site);
    }
    let mut text = format!("site: {site}\ntime: {}\ntries: {tries}\n", seconds());
    match visited {
        Err(error) => text += &format!("unreached: {error}\n"),
        Ok(visit) => {
            if let Some((version, suite, master)) = server_hello(&visit.heard) {
                text += &format!("version: {version:04x}\nsuite: {suite:04x}\nmaster: {master}\n");
            }
            text += &format!("handshake: {}\n", visit.end.replace('\n', " "));
            text.extend(visit.presented.iter().map(|der| pem(der)));
        }
    }
    text
}

/// One name a line; empty lines and those with `#` are for its reader.
fn names(list: &str) -> Vec<&str> {
    let mut names: Vec<_> = list
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

#[test]
#[ignore = "connects to every public server that TD_CHAINS/names.txt lists"]
fn collect() {
    let directory = directory();
    let list = std::fs::read_to_string(directory.join("names.txt")).unwrap();
    let sites = directory.join("sites");
    std::fs::create_dir_all(&sites).unwrap();
    let names = names(&list);
    assert!(names.iter().all(|name| DnsName::parse(name).is_ok()));
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..AT_ONCE {
            scope.spawn(|| {
                while let Some(site) = names.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let file = sites.join(site);
                    if !file.exists() {
                        std::fs::write(&file, record(site)).unwrap();
                        std::thread::sleep(PAUSE);
                    }
                }
            });
        }
    });
}

/// What `record` wrote.
struct Site {
    name: String,
    facts: BTreeMap<String, String>,
    chain: Vec<Vec<u8>>,
}

impl Site {
    fn read(text: &str) -> Self {
        let facts: BTreeMap<_, _> = text
            .lines()
            .take_while(|line| !line.starts_with("-----"))
            .filter_map(|line| line.split_once(": "))
            .map(|(fact, value)| (fact.to_owned(), value.to_owned()))
            .collect();
        let chain = CertificateDer::pem_slice_iter(text.as_bytes());
        Self {
            name: facts["site"].clone(),
            chain: chain.map(|der| der.unwrap().to_vec()).collect(),
            facts,
        }
    }

    fn fact(&self, name: &str) -> &str {
        self.facts.get(name).map_or("-", String::as_str)
    }

    fn time(&self) -> u64 {
        self.facts["time"].parse().unwrap()
    }

    /// Those its certificates name, as far as they can be read.
    fn issuers(&self) -> Vec<Vec<u8>> {
        let read = self.chain.iter().filter_map(|der| issuer(der));
        read.map(|(name, _)| name).collect()
    }
}

fn td(site: &Site, anchors: &[Anchor<'_>]) -> Result<(), X509Error> {
    let chain = Chain::parse(site.chain.iter().map(Vec::as_slice))?;
    let name = ServerName::parse(&site.name)?;
    let judged = chain.verify_server(Anchors::Listed(anchors), &name, site.time());
    judged.map(|_| ())
}

/// A certificate's issuer, as an `Anchor` has its subject, and in words: its
/// country, and its organization or name. None if it cannot be read.
fn issuer(der: &[u8]) -> Option<(Vec<u8>, String)> {
    let read = || {
        let mut body = Reader::new(Reader::new(der).take(0x30)?);
        let mut body = Reader::new(body.take(0x30)?);
        body.optional(0xa0)?;
        body.take(2)?;
        body.take(0x30)?;
        let whole = body.take(0x30)?;
        let mut parts = Reader::new(whole);
        let mut words = BTreeMap::new();
        while !parts.is_empty() {
            let mut part = Reader::new(Reader::new(parts.take(0x31)?).take(0x30)?);
            let kind = part.take(6)?;
            let word = String::from_utf8_lossy(part.any()?.value).into_owned();
            words.insert(kind.to_vec(), word);
        }
        let word = |last| words.get(&[0x55, 4, last][..]).cloned();
        let issuer = word(10).or(word(3)).unwrap_or_default();
        let country = word(6).unwrap_or_default();
        Ok::<_, X509Error>((whole.to_vec(), format!("{country} {issuer}")))
    };
    read().ok()
}

/// What is done to a site, and the roots it is judged by then.
type Spoil<'a> = (&'a str, &'a [Anchor<'static>], &'a dyn Fn(&mut Site));

/// Whether both take a chain, or refuse it, once it is spoilt in each of these
/// ways; what they say where they part. A leaf that td cannot read is refused
/// as it is, and gives no times to go by.
fn spoilt(site: &Site, anchors: &[Anchor<'static>], counts: &mut BTreeMap<String, usize>) {
    let Some(Ok(leaf)) = site.chain.first().map(|der| Certificate::parse(der)) else {
        return;
    };
    let (first, last) = (leaf.not_before(), leaf.not_after());
    let issuers = site.issuers();
    let used = |anchor: &Anchor<'_>| issuers.iter().any(|name| name == anchor.subject());
    let others: Vec<_> = anchors.iter().copied().filter(|a| !used(a)).collect();
    let flip = |site: &mut Site, at: usize| {
        if let Some(last) = site.chain.get_mut(at).and_then(|der| der.last_mut()) {
            *last ^= 1;
        }
    };
    let time = |site: &mut Site, time: u64| {
        site.facts.insert("time".into(), time.to_string());
    };
    let ways: &[Spoil<'_>] = &[
        ("another name", anchors, &|s| {
            s.name = "other.example".into()
        }),
        ("before its time", anchors, &|s| {
            time(s, first.saturating_sub(1))
        }),
        ("after its time", anchors, &|s| time(s, last + 1)),
        ("the leaf alone", anchors, &|s| s.chain.truncate(1)),
        ("the leaf's signature", anchors, &|s| flip(s, 0)),
        ("its issuer's signature", anchors, &|s| flip(s, 1)),
        ("the others turned round", anchors, &|s| {
            s.chain[1..].reverse()
        }),
        ("without its roots", &others, &|_| ()),
    ];
    for (way, anchors, spoil) in ways {
        let mut site = Site {
            name: site.name.clone(),
            facts: site.facts.clone(),
            chain: site.chain.clone(),
        };
        spoil(&mut site);
        let (ours, theirs) = (td(&site, anchors), webpki(&site, &webpki_roots(anchors)));
        if ours.is_ok() != theirs.is_ok() {
            println!("SPOILT {} {way}: td {ours:?} webpki {theirs:?}", site.name);
        }
        let word = |taken| if taken { "takes" } else { "refuses" };
        let (ours, theirs) = (word(ours.is_ok()), word(theirs.is_ok()));
        *counts
            .entry(format!("{way}: td {ours}, webpki {theirs}"))
            .or_default() += 1;
    }
}

fn webpki(site: &Site, roots: &RootCertStore) -> Result<(), rustls::Error> {
    let ders: Vec<_> = site.chain.iter().cloned().map(Into::into).collect();
    let (leaf, others) = ders.split_first().unwrap();
    let parsed = ParsedCertificate::try_from(leaf)?;
    let now = UnixTime::since_unix_epoch(Duration::from_secs(site.time()));
    verify_server_cert_signed_by_trust_anchor(&parsed, roots, others, now, ALGORITHMS.all)?;
    verify_server_name(&parsed, &site.name.as_str().try_into().unwrap())
}

/// The same roots for both, but for what webpki has no words for, a date of
/// distrust, and TUBITAK's constraint, which no `Anchor` gives back.
fn webpki_roots(anchors: &[Anchor<'static>]) -> RootCertStore {
    let roots = anchors.iter().map(|anchor| TrustAnchor {
        subject: Der::from_slice(anchor.subject()),
        subject_public_key_info: Der::from_slice(anchor.key()),
        name_constraints: None,
    });
    RootCertStore {
        roots: roots.collect(),
    }
}

/// What each says of a site: a word for both, and their reasons.
fn verdict(site: &Site, anchors: &[Anchor<'static>], roots: &RootCertStore) -> String {
    if site.chain.is_empty() {
        let why = [site.fact("unreached"), site.fact("handshake")];
        return format!("NONE {}", why.join(" "));
    }
    let (ours, theirs) = (td(site, anchors), webpki(site, roots));
    let word = match (&ours, &theirs) {
        (Ok(()), Ok(())) => "BOTH-TAKE",
        (Err(_), Err(_)) => "BOTH-REFUSE",
        (Err(_), Ok(())) => "TD-REFUSES",
        (Ok(()), Err(_)) => "TD-TAKES",
    };
    let theirs = theirs.map_err(|error| error.to_string());
    format!("{word} td {ours:?} webpki {theirs:?}")
}

fn sites(directory: &Path) -> Vec<Site> {
    let mut files: Vec<_> = std::fs::read_dir(directory.join("sites"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    let read = |file| Site::read(&std::fs::read_to_string(file).unwrap());
    files.into_iter().map(read).collect()
}

#[test]
#[ignore = "reads what `collect` left in TD_CHAINS"]
fn judge() {
    let anchors: Vec<_> = public_roots().collect::<Result<_, _>>().unwrap();
    let roots = webpki_roots(&anchors);
    let mut counts = BTreeMap::<_, usize>::new();
    let (mut spoils, mut issuers) = (BTreeMap::new(), BTreeMap::<_, usize>::new());
    let mut used = BTreeMap::<_, usize>::new();
    for site in sites(&directory()) {
        if let Some(leaf) = site.chain.first() {
            let named = issuer(leaf).map_or_else(|| "unread".into(), |(_, words)| words);
            *issuers.entry(named).or_default() += 1;
            let names = site.issuers();
            for (at, anchor) in anchors.iter().enumerate() {
                if names.iter().any(|name| name == anchor.subject()) {
                    *used.entry(at).or_default() += 1;
                }
            }
            spoilt(&site, &anchors, &mut spoils);
        }
        let verdict = verdict(&site, &anchors, &roots);
        let hello = ["version", "suite", "master"].map(|fact| site.fact(fact));
        let unread = site.chain.iter().map(|der| Certificate::parse(der));
        let unread: Vec<_> = unread.map(Result::err).collect();
        println!(
            "{} {} certificates {} bytes {} parse {unread:?} {verdict}",
            site.name,
            hello.join(" "),
            site.chain.len(),
            site.chain.iter().map(Vec::len).sum::<usize>(),
        );
        let kind = verdict.split(' ').next().unwrap().to_owned();
        *counts.entry((kind, hello.join(" "))).or_default() += 1;
    }
    println!("{counts:#?}\n{spoils:#?}\n{issuers:#?}");
    println!("roots named {} of {}", used.len(), anchors.len());
}

/// Both halves offline, as a gate runs them.
#[test]
fn what_is_written_down_reads_back() {
    let chain: Vec<_> = (0..101u8).map(|long| vec![long; long.into()]).collect();
    let mut text = String::from("site: a.example\ntime: 7\nhandshake: whole: yes\n");
    text.extend(chain.iter().map(|der| pem(der)));
    let site = Site::read(&text);
    assert_eq!((site.name.as_str(), site.time()), ("a.example", 7));
    assert_eq!(site.fact("handshake"), "whole: yes");
    assert_eq!(site.fact("unreached"), "-");
    assert_eq!(site.chain, chain);
    assert_eq!(names("b\n# x\n\na \nb\n"), ["a", "b"]);
}

/// A certificate neither can read, as the leaf or beside one, is a verdict
/// like another.
#[test]
fn a_chain_that_cannot_be_read_is_judged() {
    let anchors: Vec<_> = public_roots().collect::<Result<_, _>>().unwrap();
    let roots = webpki_roots(&anchors);
    let mut text = String::from("site: a.example\ntime: 7\n");
    text.extend([&[0x30, 1, 5][..], &[4, 0]].map(pem));
    let site = Site::read(&text);
    let mut spoils = BTreeMap::new();
    spoilt(&site, &anchors, &mut spoils);
    assert!(spoils.is_empty() && site.issuers().is_empty());
    let said = verdict(&site, &anchors, &roots);
    assert!(said.starts_with("BOTH-REFUSE td Err("), "{said}");
}

#[test]
fn what_a_server_said_first() {
    let shake = |body: &[u8]| {
        let long = body.len() as u8;
        let mut text = vec![22, 3, 3, 0, long + 4, 2, 0, 0, long];
        text.extend(body);
        // Its next record, whose head could pass for a length.
        text.extend([22, 3, 3, 0, 4, 14, 0, 0, 0]);
        text
    };
    let bare = |session: u8| {
        let mut body = vec![3, 3];
        body.extend([9; 32]);
        body.push(session);
        body.extend(vec![8; session.into()]);
        body.extend([0xc0, 0x2b, 0]);
        body
    };
    let hello = |session, extensions: &[u8]| {
        let mut body = bare(session);
        body.extend([0, extensions.len() as u8]);
        body.extend(extensions);
        shake(&body)
    };
    let new = [0, 43, 0, 2, 3, 4, 0, 51, 0, 1, 7];
    let old = [0xff, 1, 0, 1, 0, 0, 23, 0, 0];
    for session in [0, 32] {
        let said = |extensions| server_hello(&hello(session, extensions));
        assert_eq!(said(&new), Some((0x0304, 0xc02b, false)));
        assert_eq!(said(&old), Some((0x0303, 0xc02b, true)));
        assert_eq!(said(&old[..5]), Some((0x0303, 0xc02b, false)));
        assert_eq!(said(&[]), Some((0x0303, 0xc02b, false)));
        let none = server_hello(&shake(&bare(session)));
        assert_eq!(none, Some((0x0303, 0xc02b, false)));
    }
    assert_eq!(server_hello(&[21, 3, 3, 0, 2, 2, 40]), None);
    assert_eq!(server_hello(&hello(32, &new)[..60]), None);
}
