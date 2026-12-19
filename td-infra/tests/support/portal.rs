//! A fake session bus and desktop portal: the sign-in handoff to the
//! desktop's Firefox, end to end through the real CLI.
use super::login;
use crate::message::{self, Builder};
use crate::wire::{Endian, Value};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

const BUS: &str = "org.freedesktop.DBus";
const PORTAL: &str = ":1.2";
const REQUEST: &str = "/org/freedesktop/portal/desktop/request/1_5/td_infra";

/// How the fake portal answers the OpenURI request.
#[derive(Clone, Copy)]
enum Answer {
    /// Firefox took the page and the person chose: the callback gets this
    /// authorization code.
    Opened(&'static str),
    /// The portal's nonzero Response, as for no running Firefox.
    Refused(u32),
}

fn line(stream: &mut UnixStream) -> Vec<u8> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while !line.ends_with(b"\r\n") {
        stream.read_exact(&mut byte).unwrap();
        line.push(byte[0]);
    }
    line
}

fn read_frame(stream: &mut UnixStream) -> Vec<u8> {
    let mut head = [0u8; 16];
    stream.read_exact(&mut head).unwrap();
    let total = message::frame_len(&head).unwrap().unwrap();
    let mut bytes = head.to_vec();
    bytes.resize(total, 0);
    stream.read_exact(bytes.get_mut(16..).unwrap()).unwrap();
    bytes
}

fn send(
    stream: &mut UnixStream,
    builder: Builder<'_>,
    sender: &str,
    serial: u32,
    signature: &str,
    fill: impl FnOnce(&mut crate::wire::Writer) -> Result<(), crate::wire::WireError>,
) {
    let bytes = builder
        .sender(sender)
        .destination(":1.5")
        .serial(serial)
        .body(signature, fill)
        .unwrap()
        .encode()
        .unwrap();
    stream.write_all(&bytes).unwrap();
}

/// The one client, or a failed test once 30 seconds pass without it, so a
/// CLI that fails before connecting cannot hang the join.
fn accept(listener: &UnixListener) -> UnixStream {
    listener.set_nonblocking(true).unwrap();
    let until = Instant::now() + Duration::from_secs(30);
    while Instant::now() < until {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                return stream;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("the fake portal could not accept: {e}"),
        }
    }
    panic!("td-infra never called the fake portal");
}

/// The text between `start` and `end` in `link`.
fn field<'a>(link: &'a str, start: &str, end: &str) -> &'a str {
    let rest = link.split_once(start).unwrap().1;
    rest.split_once(end).map_or(rest, |(value, _)| value)
}

/// None of the sign-in's own values reached the CLI's streams.
fn assert_hidden(link: &str, text: &str) {
    for value in [
        field(link, "client_id=", "&"),
        field(link, "127.0.0.1%3A", "%2F"),
        field(link, "code_challenge=", "&"),
        field(link, "&state=", "&"),
    ] {
        assert!(value.len() >= 4, "{value}");
        assert!(!text.contains(value), "{value} in {text}");
    }
}

/// Serves one client on `socket` as broker and portal: the OpenURI link it
/// was handed.
fn portal(socket: &Path, answer: Answer) -> thread::JoinHandle<String> {
    let listener = UnixListener::bind(socket).unwrap();
    thread::spawn(move || {
        let mut stream = accept(&listener);
        assert!(line(&mut stream).starts_with(b"\0AUTH EXTERNAL "));
        stream
            .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
            .unwrap();
        // A link passes no descriptor, so none is negotiated.
        assert_eq!(line(&mut stream), b"BEGIN\r\n");
        for (member, owner) in [("Hello", ":1.5"), ("GetNameOwner", PORTAL)] {
            let call = read_frame(&mut stream);
            let (call, _) = message::decode(&call, 0).unwrap();
            assert_eq!(call.fields.member, Some(member));
            let reply = Builder::method_return(Endian::Little, call.serial);
            send(&mut stream, reply, BUS, 1, "s", |w| w.string(owner));
        }
        let call = read_frame(&mut stream);
        let (call, _) = message::decode(&call, 0).unwrap();
        assert_eq!(call.fields.member, Some("OpenURI"));
        assert_eq!(
            call.fields.interface,
            Some("org.freedesktop.portal.OpenURI")
        );
        let [Value::Str(""), Value::Str(link), Value::Array(options)] = call.args() else {
            panic!("OpenURI carries a parent, the link and options");
        };
        let options: Vec<String> = options
            .values(8)
            .unwrap()
            .iter()
            .map(|entry| {
                let pair = entry.as_seq().unwrap().values(2).unwrap();
                let [Value::Str(key), Value::Variant(value)] = pair.as_slice() else {
                    panic!("an option is a string and a variant");
                };
                let values = value.values(1).unwrap();
                format!("{key}={}", values.first().unwrap().as_str().unwrap())
            })
            .collect();
        assert_eq!(options, ["handle_token=td_infra", "td.handler=firefox"]);
        let link = link.to_string();
        let reply = Builder::method_return(Endian::Little, call.serial);
        send(&mut stream, reply, PORTAL, 2, "o", |w| {
            w.object_path(REQUEST)
        });
        let code = match answer {
            Answer::Opened(_) => 0,
            Answer::Refused(code) => code,
        };
        let signal = Builder::signal(
            Endian::Little,
            REQUEST,
            "org.freedesktop.portal.Request",
            "Response",
        );
        send(&mut stream, signal, PORTAL, 3, "ua{sv}", |w| {
            w.uint32(code);
            w.array("{sv}", |_| Ok(()))
        });
        if let Answer::Opened(code) = answer {
            login::answer(&link, code);
        }
        link
    })
}

/// The session bus address naming `socket`.
fn bus(socket: &Path) -> String {
    format!("unix:path={}", socket.display())
}

/// Runs `args` after `--context prod` with `address` as the session bus.
fn run(cli: &impl Fn() -> Command, address: &str, args: &[&str], client: &Path) -> (bool, String) {
    let output = cli()
        .env("DBUS_SESSION_BUS_ADDRESS", address)
        .args(["--context", "prod"])
        .args(args)
        .arg(client)
        .args(if args.contains(&"bootstrap") {
            &["ops@example.org"][..]
        } else {
            &[]
        })
        .output()
        .unwrap();
    let text =
        String::from_utf8(output.stderr).unwrap() + std::str::from_utf8(&output.stdout).unwrap();
    for leak in [
        "accounts.google.com",
        "state=",
        "code_challenge",
        "client_id",
    ] {
        assert!(!text.contains(leak), "{leak} in {text}");
    }
    (output.status.success(), text)
}

pub fn exercise(cli: impl Fn() -> Command, dir: &Path, token: &Path) {
    let client = dir.join("desktop.json");
    // The agent's login: Firefox opens the page, the person chooses and the
    // impersonated token is stored, while the URL never reaches a stream.
    let socket = dir.join("opened.bus");
    let portal_thread = portal(&socket, Answer::Opened("sample%2Ftoken"));
    let (ok, text) = run(
        &cli,
        &bus(&socket),
        &["--browser", "desktop", "login"],
        &client,
    );
    let link = portal_thread.join().unwrap();
    assert_hidden(&link, &text);
    assert!(ok, "{text}");
    assert!(link.starts_with(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id=123-test.apps.googleusercontent.com&"
    ));
    assert!(link.contains("&prompt=select_account&"));
    assert!(text.contains("the Google sign-in page is open in Firefox on this computer"));
    assert!(text.contains(login::signer(false)), "{text}");
    assert!(text.contains(r#""login":true"#));
    assert_eq!(std::fs::read(token).unwrap(), b"service-token");

    // Without the option a present session bus is the desktop, and the
    // administrator is named for bootstrap.
    let socket = dir.join("bootstrap.bus");
    let portal_thread = portal(&socket, Answer::Opened("sample%2Ftoken"));
    let (ok, text) = run(&cli, &bus(&socket), &["apply", "bootstrap"], &client);
    let link = portal_thread.join().unwrap();
    assert_hidden(&link, &text);
    assert!(link.contains("&prompt=select_account%20consent&"));
    assert!(!ok);
    assert!(text.contains(login::signer(true)), "{text}");
    assert!(text.contains("wrong or inactive project"), "{text}");

    // A portal that finds no running Firefox is said plainly.
    let socket = dir.join("refused.bus");
    let portal_thread = portal(&socket, Answer::Refused(2));
    let (ok, text) = run(
        &cli,
        &bus(&socket),
        &["--browser", "desktop", "login"],
        &client,
    );
    assert_hidden(&portal_thread.join().unwrap(), &text);
    assert!(!ok);
    assert!(
        text.contains("open Firefox on this computer and retry"),
        "{text}"
    );

    // No session bus: desktop is refused, and so is the default when no
    // terminal could show the URL. Print is the explicit way to show it.
    let absent = dir.join("absent.bus");
    let (ok, text) = run(
        &cli,
        &bus(&absent),
        &["--browser", "desktop", "login"],
        &client,
    );
    assert!(!ok);
    assert!(text.contains("no td desktop session"), "{text}");
    let (ok, text) = run(&cli, &bus(&absent), &["login"], &client);
    assert!(!ok);
    assert!(text.contains("--browser print"), "{text}");
    // An address naming no usable socket is no session bus by default, and
    // refused by name for desktop.
    let (ok, text) = run(&cli, "unix:abstract=td-infra", &["login"], &client);
    assert!(!ok);
    assert!(text.contains("--browser print"), "{text}");
    let (ok, text) = run(
        &cli,
        "unix:abstract=td-infra",
        &["--browser", "desktop", "login"],
        &client,
    );
    assert!(!ok);
    assert!(
        text.contains("DBUS_SESSION_BUS_ADDRESS names no single unix:path= socket"),
        "{text}"
    );
    for refused in [
        &["--browser", "firefox", "login"][..],
        &["--browser", "print", "verify-upload", "forge"],
    ] {
        let (ok, text) = run(&cli, &bus(&absent), refused, &client);
        assert!(!ok);
        assert!(text.contains("--browser"), "{text}");
    }
}
