//! The program that BoringSSL's test suite drives, a connection or more for
//! each of its tests: the suite's `PORTING.md` has the protocol. A test that
//! asks for what td-tls does not have is answered with `UNIMPLEMENTED`.
use crate::features;
use crate::link::{self, Ask, End, Host, Td};
use crate::material::{self, Minted};
use crate::mint::{self, Cert};
use std::io::Write;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use td_primitives::ec::p256::SecretKey;
use td_tls::{Alpn, Error, Version};

const UNIMPLEMENTED: u8 = 89;

/// How the suite's runner does things that make no difference here: td-tls has
/// one way to be called, always verifies and always asks for the extended
/// master secret. What a flag expects of a connection, the runner sees too.
const NO_DIFFERENCE: &[&str] = &[
    "-async",
    "-expect-extended-master-secret",
    "-implicit-handshake",
    "-no-ticket",
    "-no-tls1",
    "-no-tls11",
    "-use-custom-verify-callback",
    "-use-early-callback",
    "-use-old-client-cert-callback",
];
const NO_DIFFERENCE_WITH_VALUE: &[&str] = &[
    "-expect-curve-id",
    "-expect-msg-callback",
    "-expect-peer-signature-algorithm",
    "-read-size",
];

/// What td-tls takes, all of it always: a test that asks for less of it is run
/// with the whole, and one that asks for more is not run.
const GROUPS: &[u16] = &[0x001d, 0x0017, 0x0018];
const SIGNATURES: &[u16] = &[
    0x0403, 0x0503, 0x0603, 0x0807, 0x0804, 0x0805, 0x0806, 0x0401, 0x0501, 0x0601,
];

#[derive(Default)]
struct Test {
    port: u16,
    shim: u64,
    ipv6: bool,
    server: bool,
    trusted: Option<String>,
    certificate: Option<String>,
    key: Option<String>,
    oldest: Option<Version>,
    asks_certificate: bool,
    expected_name: Option<String>,
    refuses: bool,
    writes_first: bool,
    writes_sizes: bool,
    shuts_down: bool,
    awaits_close: bool,
    retried: Option<bool>,
    connections: u32,
    misses: bool,
}

enum Asked {
    /// Whether there is a second process for half a handshake.
    Handshaker,
    Test(Box<Test>),
    /// Something td-tls does not have.
    Unimplemented(String),
}

fn unimplemented(flag: &str) -> Result<Asked, String> {
    features::of(flag)
        .map(|feature| Asked::Unimplemented(format!("{feature}: {flag}")))
        .ok_or_else(|| format!("{flag} is not known here"))
}

fn parse(args: &[String]) -> Result<Asked, String> {
    if let Some(transport) = features::transport(args) {
        return Ok(Asked::Unimplemented(transport.into()));
    }
    let mut test = Test {
        connections: 1,
        ..Test::default()
    };
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let flag = flag.as_str();
        let none = || unimplemented(flag);
        let mut value = || args.next().ok_or_else(|| format!("{flag} without a value"));
        fn number<T: std::str::FromStr>(text: &str) -> Result<T, String> {
            text.parse().map_err(|_| format!("{text} is no number"))
        }
        match flag {
            "-is-handshaker-supported" => return Ok(Asked::Handshaker),
            "-port" => test.port = number(value()?)?,
            "-shim-id" => test.shim = number(value()?)?,
            "-ipv6" => test.ipv6 = true,
            "-server" => test.server = true,
            "-trust-cert" => test.trusted = Some(value()?.clone()),
            "-cert-file" => test.certificate = Some(value()?.clone()),
            "-key-file" => test.key = Some(value()?.clone()),
            "-min-version" => match number::<u16>(value()?)? {
                0x0304 => test.oldest = Some(Version::Tls13),
                // Older ones are not there to be had, and `-no-tls12` stays.
                ..0x0304 => {}
                _ => return none(),
            },
            "-no-tls12" => test.oldest = Some(Version::Tls13),
            "-max-version" if number::<u16>(value()?)? != 0x0304 => return none(),
            "-max-version" => {}
            "-curves" if !GROUPS.contains(&number(value()?)?) => return none(),
            "-verify-prefs" if !SIGNATURES.contains(&number(value()?)?) => return none(),
            "-curves" | "-verify-prefs" => {}
            "-verify-peer" | "-require-any-client-certificate" => test.asks_certificate = true,
            "-verify-fail" => test.refuses = true,
            "-expect-server-name" => test.expected_name = Some(value()?.clone()),
            "-shim-writes-first" => test.writes_first = true,
            "-write-different-record-sizes" => test.writes_sizes = true,
            "-shim-shuts-down" => test.shuts_down = true,
            "-check-close-notify" => test.awaits_close = true,
            "-expect-hrr" => test.retried = Some(true),
            "-expect-no-hrr" => test.retried = Some(false),
            "-resume-count" => test.connections = 1 + number::<u32>(value()?)?,
            "-expect-session-miss" => test.misses = true,
            _ if NO_DIFFERENCE.contains(&flag) => {}
            _ if NO_DIFFERENCE_WITH_VALUE.contains(&flag) => {
                value()?;
            }
            _ => return none(),
        }
    }
    if test.connections > 1 && !test.misses {
        return unimplemented("-resume-count");
    }
    if test.key.is_some() && !test.server {
        return unimplemented("-key-file");
    }
    Ok(Asked::Test(Box::new(test)))
}

fn read(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))
}

/// The private key of a PKCS#8 file, if it is one on P-256.
fn p256_key(text: &str) -> Option<SecretKey> {
    const CURVE: &[u8] = b"\x06\x08\x2a\x86\x48\xce\x3d\x03\x01\x07";
    // An ECPrivateKey's version, and the string of its 32 bytes.
    const SCALAR: &[u8] = b"\x02\x01\x01\x04\x20";
    let der = material::from_pem(text, "PRIVATE KEY")
        .ok()?
        .into_iter()
        .next()?;
    der.windows(CURVE.len()).position(|w| w == CURVE)?;
    let at = der.windows(SCALAR.len()).position(|w| w == SCALAR)? + SCALAR.len();
    SecretKey::from_bytes(der.get(at..at + 32)?.try_into().ok()?).ok()
}

/// What td's server shows: the test's own key if td can sign with it, and one
/// made here in place of RSA, which is what the suite gives a server that it
/// has no wish for.
fn identity(test: &Test) -> Result<Option<(Vec<u8>, SecretKey)>, String> {
    if let (Some(certificate), Some(key)) = (&test.certificate, &test.key) {
        let key = read(key)?;
        if let Some(key) = p256_key(&key) {
            let chain = material::from_pem(&read(certificate)?, "CERTIFICATE")?;
            return Ok(Some((chain.concat(), key)));
        }
        const RSA: &[u8] = b"\x2a\x86\x48\x86\xf7\x0d\x01\x01\x01";
        let der = material::from_pem(&key, "PRIVATE KEY")?.concat();
        if !der.windows(RSA.len()).any(|w| w == RSA) {
            return Ok(None);
        }
    }
    let minted = Minted::with(Cert::leaf("middle", 8));
    Ok(Some((minted.sent.concat(), mint::key(material::LEAF_KEY))))
}

fn connect(test: &Test) -> Result<UnixStream, String> {
    let address: SocketAddr = match test.ipv6 {
        true => (Ipv6Addr::LOCALHOST, test.port).into(),
        false => (Ipv4Addr::LOCALHOST, test.port).into(),
    };
    let mut stream = TcpStream::connect(address).map_err(|e| format!("connect: {e}"))?;
    stream
        .write_all(&test.shim.to_le_bytes())
        .map_err(|e| format!("greet the runner: {e}"))?;
    let _ = stream.set_nodelay(true);
    // What `link` asks of a socket is the same for both kinds.
    Ok(OwnedFd::from(stream).into())
}

fn exchange(test: &Test, td: &mut Td) -> Result<(), End> {
    if test.retried.is_some_and(|retried| retried != td.retried) {
        return Err(End::Broken(
            "a retry, or none, against what is meant".into(),
        ));
    }
    if test.writes_first {
        td.send(b"hello")?;
    }
    if test.writes_sizes {
        for size in [1, 255, 256, 257, 16383, 16384, 16385, 32767, 32768, 32769] {
            td.send(&vec![0x42; size])?;
        }
    }
    if test.shuts_down {
        td.close()?;
        return match test.awaits_close {
            true => td.end(),
            false => Ok(()),
        };
    }
    if !test.writes_sizes {
        while let Some(mut data) = td.next()? {
            for byte in &mut data {
                *byte ^= 0xff;
            }
            td.send(&data)?;
        }
    }
    td.close()
}

/// None if td-tls has no key such as the test's.
fn one(test: &Test) -> Result<Option<Result<(), End>>, String> {
    let other = Cert::authority("another", 7, "another", 7).der();
    let root = match test.trusted.as_deref() {
        Some(path) if !test.refuses && !path.is_empty() => {
            material::from_pem(&read(path)?, "CERTIFICATE")?.concat()
        }
        _ => other,
    };
    let oldest = test.oldest.unwrap_or(Version::Tls12);
    let established = if test.server {
        let Some((chain, key)) = identity(test)? else {
            return Ok(None);
        };
        let host = Host {
            name: test.expected_name.as_deref(),
            chain: &chain,
            key: &key,
            oldest,
            alpn: Alpn::None,
            clients: test.asks_certificate.then_some(&root),
            edit: None,
        };
        link::serve(connect(test)?, &host)
    } else {
        let ask = Ask {
            name: "test",
            oldest,
            alpn: Alpn::None,
            root: &root,
            edit: None,
        };
        link::connect(connect(test)?, &ask)
    };
    Ok(Some(established.and_then(|mut td| {
        let result = exchange(test, &mut td);
        td.leave();
        result
    })))
}

pub fn run(args: &[String]) -> ExitCode {
    let refused = |feature: &str| {
        eprintln!("not in td-tls: {feature}");
        ExitCode::from(UNIMPLEMENTED)
    };
    let test = match parse(args) {
        Ok(Asked::Test(test)) => test,
        Ok(Asked::Handshaker) => {
            println!("No");
            return ExitCode::SUCCESS;
        }
        Ok(Asked::Unimplemented(feature)) => return refused(&feature),
        Err(why) => {
            eprintln!("{why}");
            return ExitCode::FAILURE;
        }
    };
    for _ in 0..test.connections {
        match one(&test) {
            Ok(Some(Ok(()))) => {}
            Ok(None) => return refused("a server key off P-256"),
            // The runner looks for the name of the reason.
            Ok(Some(Err(End::Tls(Error::Certificate(why))))) => {
                eprintln!(":Certificate:{why:?}:");
                return ExitCode::FAILURE;
            }
            Ok(Some(Err(End::Tls(why)))) => {
                eprintln!(":{why:?}:");
                return ExitCode::FAILURE;
            }
            Ok(Some(Err(why))) => {
                eprintln!(":{why:?}:");
                return ExitCode::FAILURE;
            }
            Err(why) => {
                eprintln!("{why}");
                return ExitCode::FAILURE;
            }
        }
    }
    ExitCode::SUCCESS
}
