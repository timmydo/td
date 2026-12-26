//! What is tried. A row that refuses says who, why, and what the other side was
//! told, so that a refusal for another reason fails it.
use crate::link::{self, Ask, End, Host, Td, NAME};
use crate::material::{Kind, Minted, Shown, KINDS, LEAF_KEY};
use crate::mint;
use crate::process::{self, wait, OpenSsl};
use std::cell::Cell;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use td_primitives::ec::p256::SecretKey;
use td_tls::{Alpn, Error, Protocol, Suite, Version};
use td_x509::X509Error;

type Outcome = Result<String, String>;
pub type Row = (String, Box<dyn Fn() -> Outcome>);

/// `req` wants a section for the subject though it is told one.
const CONFIG: &str = "[req]\ndistinguished_name = subject\n[subject]\n";

const GROUPS: &[&str] = &["X25519", "P-256", "P-384"];
const TLS13: &[(&str, Suite)] = &[
    ("TLS_AES_256_GCM_SHA384", Suite::Aes256GcmSha384),
    ("TLS_AES_128_GCM_SHA256", Suite::Aes128GcmSha256),
    (
        "TLS_CHACHA20_POLY1305_SHA256",
        Suite::ChaCha20Poly1305Sha256,
    ),
];
/// The ends of TLS 1.2's names, after ECDHE and the kind of key.
const TLS12: &[(&str, Suite)] = &[
    ("AES256-GCM-SHA384", Suite::Aes256GcmSha384),
    ("AES128-GCM-SHA256", Suite::Aes128GcmSha256),
    ("CHACHA20-POLY1305", Suite::ChaCha20Poly1305Sha256),
];

/// More than one record's worth, and more than a socket holds.
const LONG: usize = 1 << 20;

/// What OpenSSL prints of a key update that it sends.
const KEY_UPDATE_SENT: &str = ">>> TLS 1.3, Handshake [length 0005], KeyUpdate";

struct Bench {
    openssl: PathBuf,
    dir: PathBuf,
    count: Cell<usize>,
    key: SecretKey,
    wrong_key: SecretKey,
}

/// One connection, or why td has none, and the program at the other end.
type Pair = (Result<Td, End>, OpenSsl);

impl Bench {
    fn socket(&self) -> String {
        self.count.set(self.count.get() + 1);
        format!("{}.sock", self.count.get())
    }

    /// td as the client of `s_server`.
    fn client(&self, shown: &Shown, options: &[&str], ask: &Ask<'_>) -> Result<Pair, String> {
        let socket = self.socket();
        let mut args = vec!["s_server", "-unix", &socket, "-naccept", "1"];
        args.extend(["-cert", &shown.certificate, "-key", &shown.key]);
        if let Some(chain) = &shown.chain {
            args.extend(["-cert_chain", chain]);
        }
        args.extend(options);
        let mut openssl = OpenSsl::start(&self.openssl, &self.dir, &args)?;
        let path = self.dir.join(&socket);
        let stream = wait("s_server to listen", || match UnixStream::connect(&path) {
            Ok(stream) => Ok(Some(stream)),
            Err(_) if openssl.is_over() => Err(format!("s_server ended: {}", openssl.output())),
            Err(_) => Ok(None),
        })?;
        Ok((link::connect(stream, ask), openssl))
    }

    /// td as the server of `s_client`, which trusts `root` alone.
    fn server(&self, root: &str, options: &[&str], host: &Host<'_>) -> Result<Pair, String> {
        let socket = self.socket();
        let listener =
            UnixListener::bind(self.dir.join(&socket)).map_err(|e| format!("bind: {e}"))?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let mut args = vec!["s_client", "-unix", &socket, "-CAfile", root];
        args.extend(["-verify_return_error", "-verify_hostname", NAME]);
        if !options.contains(&"-servername") {
            args.extend(["-servername", NAME]);
        }
        args.extend(options);
        let mut openssl = OpenSsl::start(&self.openssl, &self.dir, &args)?;
        let (stream, _) = wait("s_client to connect", || match listener.accept() {
            Ok(accepted) => Ok(Some(accepted)),
            Err(_) if openssl.is_over() => Err(format!("s_client ended: {}", openssl.output())),
            Err(_) => Ok(None),
        })?;
        Ok((link::serve(stream, host), openssl))
    }

    /// The file of a session that one OpenSSL has with another.
    fn session(&self, shown: &Shown, version: &str) -> Result<String, String> {
        let socket = self.socket();
        let file = format!("{socket}.session");
        let mut args = vec!["s_server", "-unix", &socket, "-naccept", "1", version];
        args.extend(["-cert", &shown.certificate, "-key", &shown.key]);
        if version == "-tls1_3" {
            args.push("-early_data");
        }
        let mut server = OpenSsl::start(&self.openssl, &self.dir, &args)?;
        let args = ["s_client", "-unix", &socket, "-sess_out", &file, version];
        // It tries but once, and the socket is there before `s_server` listens.
        let mut client = wait("s_client to connect", || {
            let mut client = OpenSsl::start(&self.openssl, &self.dir, &args)?;
            let connected = |stdout: &str, _: &str| stdout.contains("CONNECTED(").then_some(());
            match client.look("CONNECTED", connected) {
                Ok(()) => Ok(Some(client)),
                Err(_) if !server.is_over() => Ok(None),
                Err(e) => Err(format!("{e}\ns_server ended: {}", server.output())),
            }
        })?;
        // Behind the tickets.
        server.say("0 done\n")?;
        client.until("0 done\n")?;
        client.say("Q\n")?;
        client.finish()?;
        server.finish()?;
        Ok(file)
    }

    fn host<'a>(&'a self, chain: &'a [u8]) -> Host<'a> {
        Host {
            name: Some(NAME),
            chain,
            key: &self.key,
            oldest: Version::Tls12,
            alpn: Alpn::None,
            clients: None,
            edit: None,
        }
    }
}

fn ask(root: &[u8]) -> Ask<'_> {
    Ask {
        name: NAME,
        oldest: Version::Tls12,
        alpn: Alpn::None,
        root,
        edit: None,
    }
}

fn stands((td, openssl): Pair) -> Result<(Td, OpenSsl), String> {
    match td {
        Ok(td) => Ok((td, openssl)),
        Err(end) => Err(format!("{end:?}\n{}", tail(&openssl.output()))),
    }
}

/// The end of what OpenSSL printed, where it says what went wrong.
fn tail(output: &str) -> &str {
    let from = output.len().saturating_sub(700);
    (from..output.len())
        .find_map(|at| output.get(at..))
        .unwrap_or(output)
}

fn of_link<T>(what: &str, result: Result<T, End>) -> Result<T, String> {
    result.map_err(|end| format!("{what}: {end:?}"))
}

/// `length` bytes on one line, none of them a command to OpenSSL.
fn line(tag: char, length: usize) -> String {
    let mut text = String::from("0");
    text.extend((1..length.saturating_sub(1)).map(|at| if at % 71 == 0 { tag } else { '.' }));
    text.push('\n');
    text
}

/// Data each way.
fn talk(td: &mut Td, openssl: &mut OpenSsl, tag: char, length: usize) -> Result<(), String> {
    let mine = line(tag, length);
    of_link("send", td.send(mine.as_bytes()))?;
    openssl.until(&mine)?;
    let theirs = line(tag, length + 1);
    openssl.say(&theirs)?;
    if of_link("receive", td.read(theirs.len()))? != theirs.as_bytes() {
        return Err("td read other data than OpenSSL was given".into());
    }
    Ok(())
}

/// td closes, and OpenSSL answers with its own close.
fn close(td: &mut Td, openssl: &mut OpenSsl) -> Result<String, String> {
    of_link("close", td.close())?;
    of_link("OpenSSL's close", td.end())?;
    openssl.finish()
}

fn count(text: &str, part: &str) -> usize {
    text.matches(part).count()
}

/// Whether OpenSSL was told this alert: its number ends the line.
fn is_told(output: &str, alert: u8) -> bool {
    let told = format!("SSL alert number {alert}");
    output.lines().any(|line| line.ends_with(&told))
}

/// Both sides agree on what was chosen, and data goes both ways until td closes.
fn agree(pair: Pair, version: Version, suite: (&str, Suite)) -> Result<String, String> {
    let (mut td, mut openssl) = stands(pair)?;
    if (td.version(), td.suite) != (version, suite.1) {
        return Err(format!("td has {:?} and {:?}", td.version(), td.suite));
    }
    talk(&mut td, &mut openssl, 'a', 300)?;
    let output = close(&mut td, &mut openssl)?;
    let printed = [
        format!("CIPHER is {}", suite.0),
        format!("Cipher is {}", suite.0),
    ];
    if !printed.iter().any(|text| output.contains(text)) {
        return Err(format!("OpenSSL names another suite: {}", tail(&output)));
    }
    Ok(output)
}

/// td refuses with `error`, and OpenSSL is told `alert`.
fn td_refuses(pair: Pair, error: Error, alert: u8) -> Outcome {
    let (result, mut openssl) = pair;
    let end = match result {
        Err(end) => end,
        // The other side's last flight may be the one refused.
        Ok(mut td) => match td.end() {
            Err(end) => end,
            Ok(()) => return Err("td took it".into()),
        },
    };
    if end != End::Tls(error) {
        return Err(format!("{end:?}\n{}", tail(&openssl.output())));
    }
    let output = openssl.finish()?;
    if !is_told(&output, alert) {
        return Err(format!("OpenSSL saw no alert {alert}: {}", tail(&output)));
    }
    Ok(format!(": td refuses ({error}), alert {alert}"))
}

/// OpenSSL refuses, and tells td with `alert`.
fn openssl_refuses(pair: Pair, alert: u8) -> Outcome {
    let (result, mut openssl) = pair;
    let end = match result {
        Err(end) => end,
        Ok(mut td) => match td.end() {
            Err(end) => end,
            Ok(()) => return Err("OpenSSL took it".into()),
        },
    };
    openssl.finish()?;
    if end != End::Tls(Error::Alert(alert)) {
        return Err(format!("{end:?}\n{}", tail(&openssl.output())));
    }
    Ok(format!(": OpenSSL refuses, alert {alert}"))
}

fn spoil(record: &mut [u8]) -> bool {
    record.last_mut().map(|last| *last ^= 1).is_some()
}

/// Spoils TLS 1.2's ServerKeyExchange, at the end of its signature.
fn spoil_key_exchange(record: &mut [u8]) -> bool {
    record.first() == Some(&22) && record.get(5) == Some(&12) && spoil(record)
}

/// Another time in a hello's random value, which only its transcript tells.
fn spoil_random(record: &mut [u8]) -> bool {
    record.get_mut(11).map(|byte| *byte ^= 1).is_some()
}

struct Rows {
    bench: Rc<Bench>,
    rows: Vec<Row>,
}

impl Rows {
    fn add(&mut self, name: impl Into<String>, row: impl Fn(&Bench) -> Outcome + 'static) {
        let bench = self.bench.clone();
        self.rows.push((name.into(), Box::new(move || row(&bench))));
    }

    /// td as client, then as server, with the mint's chain and one try each.
    fn both(
        &mut self,
        name: &str,
        good: &Shown,
        options: &'static [&'static str],
        client: impl Fn(Pair) -> Outcome + 'static,
        server: impl Fn(Pair) -> Outcome + 'static,
    ) {
        let shown = good.clone();
        self.add(format!("client {name}"), move |bench| {
            client(bench.client(&shown, options, &ask(&shown.root))?)
        });
        let root = good.root_file.clone();
        self.add(format!("server {name}"), move |bench| {
            server(bench.server(&root, options, &bench.host(&Minted::good().joined()))?)
        });
    }

    fn suites_and_groups(&mut self, good: &Shown, rsa: &Shown) {
        for &suite in TLS13 {
            for &group in GROUPS {
                let name = format!("1.3 {} {group}", suite.0);
                let options = move || ["-tls1_3", "-ciphersuites", suite.0, "-groups", group];
                let shown = good.clone();
                self.add(format!("client {name}"), move |bench| {
                    let pair = bench.client(&shown, &options(), &ask(&shown.root))?;
                    agree(pair, Version::Tls13, suite).map(|_| String::new())
                });
                let root = good.root_file.clone();
                self.add(format!("server {name}"), move |bench| {
                    let chain = Minted::good().joined();
                    let pair = bench.server(&root, &options(), &bench.host(&chain))?;
                    agree(pair, Version::Tls13, suite).map(|_| String::new())
                });
            }
        }
        for &(end, suite) in TLS12 {
            for &group in GROUPS {
                for (kind, shown) in [("ECDSA", good), ("RSA", rsa)] {
                    let cipher = format!("ECDHE-{kind}-{end}");
                    let name = format!("1.2 {cipher} {group}");
                    let options = {
                        let cipher = cipher.clone();
                        move || {
                            ["-tls1_2", "-cipher", &cipher, "-groups", group].map(str::to_string)
                        }
                    };
                    let run = {
                        let (shown, options, cipher) =
                            (shown.clone(), options.clone(), cipher.clone());
                        move |bench: &Bench| {
                            let options = options();
                            let options: Vec<&str> = options.iter().map(String::as_str).collect();
                            let pair = bench.client(&shown, &options, &ask(&shown.root))?;
                            agree(pair, Version::Tls12, (&cipher, suite)).map(|_| String::new())
                        }
                    };
                    self.add(format!("client {name}"), run);
                    let root = good.root_file.clone();
                    self.add(format!("server {name}"), move |bench| {
                        let chain = Minted::good().joined();
                        let options = options();
                        let options: Vec<&str> = options.iter().map(String::as_str).collect();
                        let pair = bench.server(&root, &options, &bench.host(&chain))?;
                        // td signs with ECDSA alone, and by a key on P-256.
                        if kind == "RSA" || group != "P-256" {
                            return td_refuses(pair, Error::Negotiation, 40);
                        }
                        agree(pair, Version::Tls12, (&cipher, suite)).map(|_| String::new())
                    });
                }
            }
        }
    }

    /// TLS 1.2 with another group than the server's key is on.
    fn older_x25519(&mut self, good: &Shown) {
        for (end, suite) in TLS12 {
            let cipher = format!("ECDHE-ECDSA-{end}");
            let root = good.root_file.clone();
            self.add(format!("server 1.2 {cipher} X25519:P-256"), move |bench| {
                let chain = Minted::good().joined();
                let options = ["-tls1_2", "-cipher", &cipher, "-groups", "X25519:P-256"];
                let pair = bench.server(&root, &options, &bench.host(&chain))?;
                let output = agree(pair, Version::Tls12, (&cipher, *suite))?;
                match output.contains("Peer Temp Key: X25519") {
                    true => Ok(": by X25519".into()),
                    false => Err(format!("another group: {}", tail(&output))),
                }
            });
        }
    }

    /// Every kind of key and signature OpenSSL can show.
    fn kinds(&mut self, good: &Shown, made: &[(&'static Kind, Shown)]) {
        for &(kind, ref shown) in made {
            // One at a time, or OpenSSL takes the first that td names.
            let older = kind.older.iter().map(|&scheme| ("-tls1_2", scheme));
            for (version, scheme) in [("-tls1_3", kind.newer)].into_iter().chain(older) {
                let label = version.trim_start_matches("-tls").replace('_', ".");
                let shown = shown.clone();
                self.add(
                    format!("client {label}, server's key {} by {scheme}", kind.name),
                    move |bench| {
                        let options = [version, "-sigalgs", scheme];
                        let pair = bench.client(&shown, &options, &ask(&shown.root))?;
                        // In TLS 1.2 td's groups say that it takes no such key.
                        if (version, kind.name) == ("-tls1_2", "p521") {
                            return openssl_refuses(pair, 40);
                        }
                        let (mut td, mut openssl) = stands(pair)?;
                        talk(&mut td, &mut openssl, 'k', 300)?;
                        close(&mut td, &mut openssl).map(|_| String::new())
                    },
                );
            }
            let (root, shown) = (good.root_file.clone(), shown.clone());
            self.add(
                format!("server 1.3, client's key {} by {}", kind.name, kind.newer),
                move |bench| {
                    // The second is for td's own signature.
                    let schemes = format!("{}:ecdsa_secp256r1_sha256", kind.newer);
                    let options = [
                        "-cert",
                        &shown.certificate,
                        "-key",
                        &shown.key,
                        "-sigalgs",
                        &schemes,
                    ];
                    let chain = Minted::good().joined();
                    let host = Host {
                        clients: Some(&shown.root),
                        ..bench.host(&chain)
                    };
                    let (mut td, mut openssl) = stands(bench.server(&root, &options, &host)?)?;
                    if td.certificates.len() != 1 {
                        return Err(format!("{} certificates", td.certificates.len()));
                    }
                    talk(&mut td, &mut openssl, 'c', 300)?;
                    close(&mut td, &mut openssl).map(|_| String::new())
                },
            );
        }
    }

    fn client_certificates(&mut self, good: &Shown, bad: &[(&'static str, Shown, Error, u8)]) {
        let with = |bench: &Bench, good: &Shown, options: &[&str], root: &[u8]| {
            let chain = Minted::good().joined();
            let host = Host {
                clients: Some(root),
                ..bench.host(&chain)
            };
            bench.server(&good.root_file, options, &host)
        };
        let mine = good.clone();
        self.add("server 1.3, client's chain of two", move |bench| {
            let issuers = mine.chain.as_deref().unwrap_or_default();
            let options = [
                "-cert",
                &mine.certificate,
                "-key",
                &mine.key,
                "-cert_chain",
                issuers,
            ];
            let (mut td, mut openssl) = stands(with(bench, &mine, &options, &mine.root)?)?;
            if td.certificates != Minted::good().sent {
                return Err("another chain than the client's".into());
            }
            talk(&mut td, &mut openssl, 'c', 300)?;
            close(&mut td, &mut openssl).map(|_| String::new())
        });
        let mine = good.clone();
        self.add("server 1.3, client shows no certificate", move |bench| {
            td_refuses(
                with(bench, &mine, &[], &mine.root)?,
                Error::Uncertified,
                116,
            )
        });
        let mine = good.clone();
        self.add("server 1.2, asked for client certificates", move |bench| {
            let pair = with(bench, &mine, &["-tls1_2"], &mine.root)?;
            td_refuses(pair, Error::Version, 70)
        });
        for (name, shown, error, alert) in bad {
            let (mine, shown, error, alert) = (good.clone(), shown.clone(), *error, *alert);
            self.add(format!("server 1.3, client's {name}"), move |bench| {
                let issuers = shown.chain.as_deref().unwrap_or_default();
                let key = shown.key.as_str();
                let options = [
                    "-cert",
                    &shown.certificate,
                    "-key",
                    key,
                    "-cert_chain",
                    issuers,
                ];
                td_refuses(with(bench, &mine, &options, &shown.root)?, error, alert)
            });
        }
        // td's client has no certificate to show.
        for (version, name, alert) in [("-tls1_3", "1.3", 116), ("-tls1_2", "1.2", 40)] {
            let mine = good.clone();
            self.add(
                format!("client {name}, certificate asked for"),
                move |bench| {
                    let options = [version, "-verify", "1"];
                    let (mut td, mut openssl) =
                        stands(bench.client(&mine, &options, &ask(&mine.root))?)?;
                    talk(&mut td, &mut openssl, 'v', 300)?;
                    close(&mut td, &mut openssl).map(|_| String::new())
                },
            );
            let mine = good.clone();
            self.add(
                format!("client {name}, certificate required"),
                move |bench| {
                    let options = [version, "-Verify", "1"];
                    openssl_refuses(bench.client(&mine, &options, &ask(&mine.root))?, alert)
                },
            );
        }
    }

    fn application_protocols(&mut self, good: &Shown) {
        for (version, label) in [("-tls1_3", "1.3"), ("-tls1_2", "1.2")] {
            for (offer, mine, chosen) in [
                ("h2,http/1.1", Alpn::Http2OrHttp1, Protocol::Http2),
                ("http/1.1", Alpn::Http2OrHttp1, Protocol::Http1),
                ("h2,http/1.1", Alpn::Http1, Protocol::Http1),
            ] {
                let name = format!("{label} ALPN {offer} against {mine:?}");
                let settle = move |pair: Pair| {
                    let (mut td, mut openssl) = stands(pair)?;
                    if td.protocol != Some(chosen) {
                        return Err(format!("td has {:?}", td.protocol));
                    }
                    talk(&mut td, &mut openssl, 'p', 300)?;
                    let output = close(&mut td, &mut openssl)?;
                    let wire = match chosen {
                        Protocol::Http1 => "http/1.1",
                        Protocol::Http2 => "h2",
                    };
                    let printed = [
                        format!("ALPN protocol: {wire}\n"),
                        format!("ALPN protocols selected: {wire}\n"),
                    ];
                    if !printed.iter().any(|text| output.contains(text)) {
                        return Err(format!("OpenSSL has another: {output}"));
                    }
                    Ok(String::new())
                };
                let shown = good.clone();
                self.add(format!("client {name}"), move |bench| {
                    let ask = Ask {
                        alpn: mine,
                        ..ask(&shown.root)
                    };
                    settle(bench.client(&shown, &[version, "-alpn", offer], &ask)?)
                });
                let root = good.root_file.clone();
                self.add(format!("server {name}"), move |bench| {
                    let chain = Minted::good().joined();
                    let host = Host {
                        alpn: mine,
                        ..bench.host(&chain)
                    };
                    settle(bench.server(&root, &[version, "-alpn", offer], &host)?)
                });
            }
            let shown = good.clone();
            self.add(
                format!("client {label} ALPN with nothing in common"),
                move |bench| {
                    let ask = Ask {
                        alpn: Alpn::Http1,
                        ..ask(&shown.root)
                    };
                    openssl_refuses(
                        bench.client(&shown, &[version, "-alpn", "other"], &ask)?,
                        120,
                    )
                },
            );
            let root = good.root_file.clone();
            self.add(
                format!("server {label} ALPN with nothing in common"),
                move |bench| {
                    let chain = Minted::good().joined();
                    let host = Host {
                        alpn: Alpn::Http1,
                        ..bench.host(&chain)
                    };
                    let pair = bench.server(&root, &[version, "-alpn", "other"], &host)?;
                    td_refuses(pair, Error::Protocol, 120)
                },
            );
        }
    }

    fn shapes(&mut self, good: &Shown) {
        let much = |pair: Pair| {
            let (mut td, mut openssl) = stands(pair)?;
            talk(&mut td, &mut openssl, 'm', LONG)?;
            close(&mut td, &mut openssl).map(|_| String::new())
        };
        for (name, options) in [
            ("1.3, a MiB each way", &["-tls1_3"] as &[&str]),
            ("1.2, a MiB each way", &["-tls1_2"]),
            ("1.3, records of 512", &["-tls1_3", "-max_send_frag", "512"]),
            ("1.2, records of 512", &["-tls1_2", "-max_send_frag", "512"]),
            (
                "1.3, padded records",
                &["-tls1_3", "-record_padding", "4096"],
            ),
            ("1.3, no middlebox mode", &["-tls1_3", "-no_middlebox"]),
            ("as OpenSSL is by default", &[]),
        ] {
            self.both(name, good, options, much, much);
        }
        let again = |pair: Pair| {
            let (mut td, mut openssl) = stands(pair)?;
            talk(&mut td, &mut openssl, 'h', 300)?;
            let output = close(&mut td, &mut openssl)?;
            match count(&output, ", ClientHello") {
                2 => Ok(": two hellos".into()),
                other => Err(format!("{other} hellos, where a retry has two")),
            }
        };
        let shown = good.clone();
        self.add("client 1.3, HelloRetryRequest", move |bench| {
            let options = ["-tls1_3", "-groups", "P-384", "-msg"];
            again(bench.client(&shown, &options, &ask(&shown.root))?)
        });
        for groups in ["P-521:P-384", "X448:P-256", "P-521:X25519"] {
            let root = good.root_file.clone();
            self.add(
                format!("server 1.3, HelloRetryRequest, {groups} offered"),
                move |bench| {
                    let chain = Minted::good().joined();
                    let options = ["-tls1_3", "-groups", groups, "-msg"];
                    again(bench.server(&root, &options, &bench.host(&chain))?)
                },
            );
        }
        let root = good.root_file.clone();
        self.add("server, extensions td does not have", move |bench| {
            let chain = Minted::good().joined();
            let options = [
                "-status",
                "-enable_server_rpk",
                "-use_srtp",
                "SRTP_AES128_CM_SHA1_80",
            ];
            let pair = bench.server(&root, &options, &bench.host(&chain))?;
            let (mut td, mut openssl) = stands(pair)?;
            talk(&mut td, &mut openssl, 'e', 300)?;
            close(&mut td, &mut openssl).map(|_| String::new())
        });
        let root = good.root_file.clone();
        self.add("server 1.3, a PSK offered", move |bench| {
            let chain = Minted::good().joined();
            let options = ["-tls1_3", "-psk", "00112233445566778899aabbccddeeff"];
            let pair = bench.server(&root, &options, &bench.host(&chain))?;
            let (mut td, mut openssl) = stands(pair)?;
            talk(&mut td, &mut openssl, 's', 300)?;
            let output = close(&mut td, &mut openssl)?;
            match output.contains("\nNew, TLSv1.3") {
                true => Ok(": a full handshake".into()),
                false => Err(format!("not a full handshake: {output}")),
            }
        });
    }

    /// Tickets from an OpenSSL server that was there before td's. Neither side
    /// may take its session up again.
    fn tickets(&mut self, good: &Shown) {
        for (version, label) in [("-tls1_3", "1.3"), ("-tls1_2", "1.2")] {
            let shown = good.clone();
            self.add(
                format!("server {label}, another server's ticket offered"),
                move |bench| {
                    let session = bench.session(&shown, version)?;
                    let chain = Minted::good().joined();
                    let options = [version, "-sess_in", &session];
                    let pair = bench.server(&shown.root_file, &options, &bench.host(&chain))?;
                    let (mut td, mut openssl) = stands(pair)?;
                    talk(&mut td, &mut openssl, 't', 300)?;
                    let output = close(&mut td, &mut openssl)?;
                    match output.contains("\nNew, TLSv1.") && !output.contains("\nReused, ") {
                        true => Ok(": a full handshake".into()),
                        false => Err(format!("not a full handshake: {}", tail(&output))),
                    }
                },
            );
        }
        let shown = good.clone();
        self.add("server 1.3, early data", move |bench| {
            let session = bench.session(&shown, "-tls1_3")?;
            let chain = Minted::good().joined();
            // Any file will do for the data.
            let options = [
                "-tls1_3",
                "-sess_in",
                &session,
                "-early_data",
                "openssl.cnf",
            ];
            let pair = bench.server(&shown.root_file, &options, &bench.host(&chain))?;
            // It is not skipped, so it does not open as what must come next.
            td_refuses(pair, Error::Record, 20)
        });
    }

    fn long_chains(&mut self, dir: &Path) -> Result<(), String> {
        for (name, count, size) in [("eight of 8 KB", 8, 8000), ("two of 32 KB", 2, 32000)] {
            let minted = Minted::long(count, size);
            let shown = minted.write(dir, &format!("long-{count}"))?;
            for (version, label) in [("-tls1_3", "1.3"), ("-tls1_2", "1.2")] {
                let mine = shown.clone();
                self.add(format!("client {label}, a chain of {name}"), move |bench| {
                    let pair = bench.client(&mine, &[version], &ask(&mine.root))?;
                    let (mut td, mut openssl) = stands(pair)?;
                    talk(&mut td, &mut openssl, 'l', 300)?;
                    close(&mut td, &mut openssl).map(|_| String::new())
                });
                let (mine, sent) = (shown.clone(), minted.joined());
                self.add(format!("server {label}, a chain of {name}"), move |bench| {
                    let pair = bench.server(&mine.root_file, &[version], &bench.host(&sent))?;
                    let (mut td, mut openssl) = stands(pair)?;
                    talk(&mut td, &mut openssl, 'l', 300)?;
                    close(&mut td, &mut openssl).map(|_| String::new())
                });
            }
        }
        // td reads eight, and so finds no way to the root.
        let shown = Minted::long(9, 1000).write(dir, "long-9")?;
        self.add("client 1.3, a chain of nine", move |bench| {
            let pair = bench.client(&shown, &["-tls1_3"], &ask(&shown.root))?;
            td_refuses(pair, Error::Certificate(X509Error::Untrusted), 48)
        });
        let shown = Minted::long(3, 30000).write(dir, "long-3")?;
        self.add("client 1.3, a chain past its storage", move |bench| {
            let pair = bench.client(&shown, &["-tls1_3"], &ask(&shown.root))?;
            td_refuses(pair, Error::Limit, 80)
        });
        Ok(())
    }

    fn key_updates(&mut self, good: &Shown) {
        let update = |pair: Pair| {
            let (mut td, mut openssl) = stands(pair)?;
            talk(&mut td, &mut openssl, 'u', 300)?;
            // `k` tells of one, `K` also asks for td's.
            for (before, command) in ["k\n", "K\n", "K\n", "k\n", "K\n"].iter().enumerate() {
                openssl.say(command)?;
                // It may read a command and what is typed behind it as one, so
                // it must have done the first: `s_client` says that it has, and
                // `s_server` that it tells td.
                openssl.look("that it updates its key", |stdout, stderr| {
                    let done = count(stderr, "KEYUPDATE\n").max(count(stdout, KEY_UPDATE_SENT));
                    (done > before).then_some(())
                })?;
                talk(&mut td, &mut openssl, 'u', 300)?;
                talk(&mut td, &mut openssl, 'U', 9000)?;
            }
            let output = close(&mut td, &mut openssl)?;
            let (theirs, mine) = (
                count(&output, KEY_UPDATE_SENT),
                count(&output, "<<< TLS 1.3, Handshake [length 0005], KeyUpdate"),
            );
            match (theirs, mine) {
                (5, 3) => Ok(": five from OpenSSL, three from td".into()),
                _ => Err(format!("{theirs} from OpenSSL, {mine} from td")),
            }
        };
        self.both(
            "1.3, key updates",
            good,
            &["-tls1_3", "-msg"],
            update,
            update,
        );
    }

    fn endings(&mut self, good: &Shown) {
        for (version, label) in [(&["-tls1_3"] as &[&str], "1.3"), (&["-tls1_2"], "1.2")] {
            let closes = |pair: Pair| {
                let (mut td, mut openssl) = stands(pair)?;
                talk(&mut td, &mut openssl, 'q', 300)?;
                openssl.say("Q\n")?;
                of_link("OpenSSL's close", td.end())?;
                td.close().map_err(|end| format!("{end:?}"))?;
                openssl.finish().map(|_| String::new())
            };
            let root = good.root_file.clone();
            self.add(format!("server {label}, OpenSSL closes"), move |bench| {
                let chain = Minted::good().joined();
                closes(bench.server(&root, version, &bench.host(&chain))?)
            });
            // `s_server` closes in good order in this mode alone.
            let shown = good.clone();
            self.add(format!("client {label}, OpenSSL closes"), move |bench| {
                let options = [version, &["-rev"]].concat();
                let pair = bench.client(&shown, &options, &ask(&shown.root))?;
                let (mut td, mut openssl) = stands(pair)?;
                of_link("send", td.send(b"abc\n"))?;
                if of_link("receive", td.read(4))? != b"cba\n" {
                    return Err("not what td sent, reversed".into());
                }
                of_link("send", td.send(b"CLOSE\n"))?;
                of_link("OpenSSL's close", td.end())?;
                of_link("close", td.close())?;
                openssl.finish().map(|_| String::new())
            });
            let cut = |pair: Pair| {
                let (mut td, mut openssl) = stands(pair)?;
                talk(&mut td, &mut openssl, 'x', 300)?;
                openssl.kill();
                match td.end() {
                    Err(End::Cut) => Ok(": td tells it from a close".into()),
                    other => Err(format!("{other:?}")),
                }
            };
            self.both(
                &format!("{label}, OpenSSL is cut off"),
                good,
                version,
                cut,
                cut,
            );
            let drops = |pair: Pair| {
                let (mut td, mut openssl) = stands(pair)?;
                talk(&mut td, &mut openssl, 'd', 300)?;
                drop(td);
                let output = openssl.finish()?;
                match output.contains("unexpected eof while reading") {
                    true => Ok(": OpenSSL tells it from a close".into()),
                    false => Err(tail(&output).to_string()),
                }
            };
            self.both(
                &format!("{label}, td is cut off"),
                good,
                version,
                drops,
                drops,
            );
            let spoiled = |pair: Pair| {
                let (mut td, mut openssl) = stands(pair)?;
                talk(&mut td, &mut openssl, 'r', 300)?;
                td.edit(spoil);
                of_link("send", td.send(b"never seen\n"))?;
                openssl_refuses((Ok(td), openssl), 20)
            };
            let name = format!("{label}, a record of td's altered");
            self.both(&name, good, version, spoiled, spoiled);
            let spoiled = |pair: Pair| {
                let (mut td, mut openssl) = stands(pair)?;
                talk(&mut td, &mut openssl, 'r', 300)?;
                td.edit_received(spoil);
                openssl.say("never seen\n")?;
                td_refuses((Ok(td), openssl), Error::Record, 20)
            };
            let name = format!("{label}, a record of OpenSSL's altered");
            self.both(&name, good, version, spoiled, spoiled);
        }
    }

    fn refusals(&mut self, good: &Shown) {
        const OLD: &[&str] = &["-tls1_1", "-cipher", "ALL:@SECLEVEL=0"];
        self.both(
            "TLS 1.1",
            good,
            OLD,
            |pair| openssl_refuses(pair, 70),
            |pair| td_refuses(pair, Error::Version, 70),
        );
        self.both(
            "1.2 without the extended master secret",
            good,
            &["-tls1_2", "-no_ems"],
            |pair| td_refuses(pair, Error::Unbound, 40),
            |pair| td_refuses(pair, Error::Unbound, 40),
        );
        self.both(
            "1.3 with no group in common",
            good,
            &["-tls1_3", "-groups", "P-521:X448"],
            |pair| openssl_refuses(pair, 40),
            |pair| td_refuses(pair, Error::Negotiation, 40),
        );
        self.both(
            "1.2 with no group in common",
            good,
            &["-tls1_2", "-groups", "P-521:X448"],
            |pair| openssl_refuses(pair, 40),
            |pair| td_refuses(pair, Error::Negotiation, 40),
        );
        self.both(
            "1.3 with no suite in common",
            good,
            &["-tls1_3", "-ciphersuites", "TLS_AES_128_CCM_SHA256"],
            |pair| openssl_refuses(pair, 40),
            |pair| td_refuses(pair, Error::Negotiation, 40),
        );
        let signs = |pair| td_refuses(pair, Error::Negotiation, 40);
        for (version, label) in [("-tls1_3", "1.3"), ("-tls1_2", "1.2")] {
            let root = good.root_file.clone();
            self.add(
                format!("server {label}, a client that takes no signature of td's"),
                move |bench| {
                    let chain = Minted::good().joined();
                    let options = [version, "-sigalgs", "ECDSA+SHA384:RSA-PSS+SHA256"];
                    signs(bench.server(&root, &options, &bench.host(&chain))?)
                },
            );
        }
        self.both(
            "1.2 with CBC suites alone",
            good,
            &["-tls1_2", "-cipher", "ECDHE-ECDSA-AES128-SHA256"],
            |pair| openssl_refuses(pair, 40),
            |pair| td_refuses(pair, Error::Negotiation, 40),
        );
        let shown = good.clone();
        self.add("client of 1.3 alone, 1.2 spoken", move |bench| {
            let ask = Ask {
                oldest: Version::Tls13,
                ..ask(&shown.root)
            };
            openssl_refuses(bench.client(&shown, &["-tls1_2"], &ask)?, 70)
        });
        let root = good.root_file.clone();
        self.add("server of 1.3 alone, 1.2 spoken", move |bench| {
            let chain = Minted::good().joined();
            let host = Host {
                oldest: Version::Tls13,
                ..bench.host(&chain)
            };
            td_refuses(
                bench.server(&root, &["-tls1_2"], &host)?,
                Error::Version,
                70,
            )
        });
        let root = good.root_file.clone();
        self.add("server, a name it does not have", move |bench| {
            let chain = Minted::good().joined();
            let options = ["-servername", "other.example"];
            let pair = bench.server(&root, &options, &bench.host(&chain))?;
            td_refuses(pair, Error::Host, 112)
        });
        for (version, label) in [("-tls1_3", "1.3"), ("-tls1_2", "1.2")] {
            let root = good.root_file.clone();
            self.add(
                format!("server {label}, signing with another key"),
                move |bench| {
                    let chain = Minted::good().joined();
                    let host = Host {
                        key: &bench.wrong_key,
                        ..bench.host(&chain)
                    };
                    openssl_refuses(bench.server(&root, &[version], &host)?, 51)
                },
            );
        }
        let shown = good.clone();
        self.add("client 1.3, the server's hello altered", move |bench| {
            let ask = Ask {
                edit: Some(spoil_random),
                ..ask(&shown.root)
            };
            // Each has other keys, so not even the alert can be read.
            let (result, mut openssl) = bench.client(&shown, &["-tls1_3"], &ask)?;
            let output = openssl.finish()?;
            match result {
                Err(End::Tls(Error::Record)) if output.contains("bad record mac") => {
                    Ok(": neither side reads the other".into())
                }
                Err(end) => Err(format!("{end:?}: {}", tail(&output))),
                Ok(_) => Err("td took it".into()),
            }
        });
        let shown = good.clone();
        self.add("client 1.2, the server's hello altered", move |bench| {
            let ask = Ask {
                edit: Some(spoil_random),
                ..ask(&shown.root)
            };
            td_refuses(
                bench.client(&shown, &["-tls1_2"], &ask)?,
                Error::Signature,
                51,
            )
        });
        let root = good.root_file.clone();
        self.add("server 1.3, the client's hello altered", move |bench| {
            let chain = Minted::good().joined();
            let host = Host {
                edit: Some(spoil_random),
                ..bench.host(&chain)
            };
            openssl_refuses(bench.server(&root, &["-tls1_3"], &host)?, 20)
        });
        let root = good.root_file.clone();
        self.add("server 1.2, the client's hello altered", move |bench| {
            let chain = Minted::good().joined();
            let host = Host {
                edit: Some(spoil_random),
                ..bench.host(&chain)
            };
            openssl_refuses(bench.server(&root, &["-tls1_2"], &host)?, 51)
        });
        let shown = good.clone();
        self.add("client 1.2, the server's signature altered", move |bench| {
            let ask = Ask {
                edit: Some(spoil_key_exchange),
                ..ask(&shown.root)
            };
            td_refuses(
                bench.client(&shown, &["-tls1_2"], &ask)?,
                Error::Signature,
                51,
            )
        });
    }

    /// Chains that are wrong, as (name, chain, td's error and alert, OpenSSL's).
    fn bad_chains(
        &mut self,
        dir: &Path,
        good: &Shown,
    ) -> Result<Vec<(&'static str, Shown, Error, u8)>, String> {
        let mut bad = vec![];
        for (name, file, minted, error, alert, theirs) in [
            (
                "expired certificate",
                "expired",
                Minted::expired(),
                X509Error::Expired,
                45,
                45,
            ),
            (
                "unknown root",
                "stranger",
                Minted::stranger(),
                X509Error::Untrusted,
                48,
                48,
            ),
            (
                "root of that name with another key",
                "namesake",
                Minted::namesake(),
                X509Error::Signature,
                42,
                51,
            ),
            (
                "certificate with a bad signature",
                "missigned",
                Minted::missigned(),
                X509Error::Signature,
                42,
                51,
            ),
        ] {
            let shown = minted.write(dir, file)?;
            let error = Error::Certificate(error);
            for (version, label) in [("-tls1_3", "1.3"), ("-tls1_2", "1.2")] {
                let mine = shown.clone();
                self.add(format!("client {label}, {name}"), move |bench| {
                    td_refuses(
                        bench.client(&mine, &[version], &ask(&mine.root))?,
                        error,
                        alert,
                    )
                });
                let (mine, sent) = (shown.clone(), minted.joined());
                self.add(format!("server {label}, {name}"), move |bench| {
                    let host = bench.host(&sent);
                    openssl_refuses(bench.server(&mine.root_file, &[version], &host)?, theirs)
                });
            }
            bad.push((name, shown, error, alert));
        }
        for (version, label) in [("-tls1_3", "1.3"), ("-tls1_2", "1.2")] {
            let shown = good.clone();
            self.add(format!("client {label}, wrong name"), move |bench| {
                let ask = Ask {
                    name: "other.example",
                    ..ask(&shown.root)
                };
                let error = Error::Certificate(X509Error::Name);
                td_refuses(bench.client(&shown, &[version], &ask)?, error, 42)
            });
            let root = good.root_file.clone();
            self.add(format!("server {label}, wrong name"), move |bench| {
                let chain = Minted::good().joined();
                let options = [version, "-verify_hostname", "other.example"];
                openssl_refuses(bench.server(&root, &options, &bench.host(&chain))?, 42)
            });
        }
        Ok(bad)
    }

    fn renegotiation(&mut self, good: &Shown) {
        self.both(
            "1.2, renegotiation asked for",
            good,
            &["-tls1_2"],
            |pair| {
                let (mut td, mut openssl) = stands(pair)?;
                talk(&mut td, &mut openssl, 'n', 300)?;
                openssl.say("r\n")?;
                // Told no, a server may go on: OpenSSL gives up.
                match td.end() {
                    Err(End::Tls(Error::Alert(40))) => {}
                    end => return Err(format!("{end:?}\n{}", tail(&openssl.output()))),
                }
                let output = openssl.finish()?;
                if !output.contains("no renegotiation") {
                    return Err(tail(&output).into());
                }
                Ok(": td answers no_renegotiation, OpenSSL ends".into())
            },
            |pair| {
                let (mut td, mut openssl) = stands(pair)?;
                talk(&mut td, &mut openssl, 'n', 300)?;
                openssl.say("R\n")?;
                td_refuses((Ok(td), openssl), Error::Unexpected, 10)
            },
        );
    }
}

pub fn all(openssl: &Path, dir: &Path) -> Result<Vec<Row>, String> {
    std::fs::write(dir.join("openssl.cnf"), CONFIG).map_err(|e| format!("openssl.cnf: {e}"))?;
    let version = process::run(openssl, dir, &["version"])?;
    println!("against {}", String::from_utf8_lossy(&version).trim());
    let mut rows = Rows {
        bench: Rc::new(Bench {
            openssl: openssl.into(),
            dir: dir.into(),
            count: Cell::new(0),
            key: mint::key(LEAF_KEY),
            wrong_key: mint::key(LEAF_KEY + 1),
        }),
        rows: vec![],
    };
    let good = Minted::good().write(dir, "good")?;
    let mut made = vec![];
    for kind in KINDS {
        made.push((kind, kind.make(openssl, dir)?));
    }
    let (_, rsa) = made
        .iter()
        .find(|(kind, _)| kind.is_rsa)
        .ok_or("no RSA kind")?;
    rows.suites_and_groups(&good, &rsa.clone());
    rows.older_x25519(&good);
    rows.kinds(&good, &made);
    let bad = rows.bad_chains(dir, &good)?;
    rows.client_certificates(&good, &bad);
    rows.application_protocols(&good);
    rows.shapes(&good);
    rows.tickets(&good);
    rows.long_chains(dir)?;
    rows.key_updates(&good);
    rows.endings(&good);
    rows.refusals(&good);
    rows.renegotiation(&good);
    Ok(rows.rows)
}

#[cfg(test)]
mod tests {
    use super::is_told;

    #[test]
    fn an_alert_is_told_by_its_whole_number() {
        let output = "read R BLOCK\nerror:0A000153:c:916:SSL alert number 100\nDONE\n";
        assert!(is_told(output, 100));
        assert!(!is_told(output, 10));
        assert!(!is_told("SSL alert number 109\n", 10));
    }
}
