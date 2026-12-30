#![deny(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]

//! td-open — hands one `http`, `https` or `td-mux` link, or one local file, to the
//! browser, or for `td-mux` to a terminal, through the desktop portal and waits for its answer
//! (applications/updates.md#opening-links-and-attachments). A jailed application's manifest names
//! it as `$BROWSER` and `$OPENER`: td-ui's opener runs it with a link or a `file://` URL, and
//! td-mail's attachment opener with a path. A link goes to `OpenURI`; a file is opened here, in the
//! application's own view, and its descriptor goes to `OpenFile`, which copies it for the browser.
//! `--with firefox`, `--with web` (links) or `--with pdf` (files) asks for that handler by the
//! request's `td.handler` option; without it the portal decides, offering a PDF to td-pdf-view
//! and Firefox for the person to choose. The portal, not this program, decides what is opened and
//! by whom.

// The bus address, bounded connect and SASL opening every td client shares.
#[path = "../../td-busd/src/bus_client.rs"]
mod bus_client;
#[path = "../../td-busd/src/message.rs"]
#[allow(
    dead_code,
    reason = "the shared broker codec is broader than one client"
)]
mod message;
#[path = "../../td-busd/src/name.rs"]
#[allow(
    dead_code,
    reason = "the shared broker codec is broader than one client"
)]
mod name;
#[path = "../../td-busd/src/wire.rs"]
#[allow(
    dead_code,
    reason = "the shared broker codec is broader than one client"
)]
mod wire;
// The portal request td-infra's sign-in handoff makes too.
#[path = "../../td-busd/src/portal_open.rs"]
mod portal_open;
// The shared credential-descriptor module (UNSAFE.md, td-portal,
// UNSAFE.md, td-open): td-open sends one descriptor with OpenFile and receives
// none.
#[path = "../../td-secret/src/sys.rs"]
#[allow(
    dead_code,
    reason = "the shared descriptor module also receives and adopts"
)]
mod sys;

use portal_open::Failure;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

const USAGE: &str = "usage: td-open [--with firefox|web|pdf] LINK|FILE-URL|PATH";
const TOKEN: &str = "td_open";
/// Room for a remote error's name and text.
const MAX_REFUSAL: usize = 512;
/// The portal answers a request within 190 seconds: 20 to find a running
/// handler, 110 for the open-with card and the start it picks, 30 for the
/// picked handler to take its name and answer, each enforced on its
/// 10-second audit. This outlasts that.
const DEADLINE: Duration = Duration::from_secs(200);
/// Opening a FIFO for reading would otherwise wait for a writer before the
/// regular-file check could refuse it; a regular file's reads ignore it.
const O_NONBLOCK: i32 = 0o4000;
/// A terminal named as the file must not become this process's.
const O_NOCTTY: i32 = 0o400;

fn web_link(arguments: &[OsString]) -> Option<&str> {
    let (Some("firefox"), argument) = self::arguments(arguments).ok()? else {
        return None;
    };
    let link = argument.to_str()?;
    let scheme = link.split_once("://")?.0;
    (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")).then_some(link)
}

fn handoff(arguments: &[OsString]) -> Option<ExitCode> {
    let link = web_link(arguments)?;
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok()?;
    let path = Path::new(bus_client::unix_path(&address)?);
    let uid = fs::metadata("/proc/self").ok()?.uid();
    Some(
        match portal_open::firefox(path, uid, link, &mut [0u8; portal_open::MAX_FRAME]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(failure) => failure_status(&failure),
        },
    )
}

fn failure_status(failure: &Failure) -> ExitCode {
    match failure {
        Failure::NoBrowser => ExitCode::from(portal_open::ABSENT),
        Failure::TimedOut => ExitCode::from(portal_open::LATE_REPLY),
        _ => ExitCode::FAILURE,
    }
}

fn main() -> ExitCode {
    let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
    if std::env::var_os(portal_open::WEB_HANDOFF).is_some() {
        return handoff(&arguments).unwrap_or(ExitCode::FAILURE);
    }
    match run(arguments) {
        Ok(Outcome::Opened) => ExitCode::SUCCESS,
        Ok(Outcome::NotRunning(browser)) => {
            let _ = writeln!(
                std::io::stderr().lock(),
                "td-open: {browser} is not running"
            );
            failure_status(&Failure::NoBrowser)
        }
        Err(why) => {
            let _ = writeln!(std::io::stderr().lock(), "td-open: {why}");
            ExitCode::FAILURE
        }
    }
}

/// How a request ended that the portal answered as it should.
#[derive(Debug, PartialEq)]
enum Outcome {
    Opened,
    /// The portal found the browser asked for nowhere, and says so only to a
    /// caller outside every jail. A status of its own lets one that has just
    /// started that browser ask again.
    NotRunning(&'static str),
}

/// What the one argument names: a link the portal hands on as it is, or a
/// file this program opens and passes by descriptor.
enum Target {
    Link(String),
    File(File),
}

/// `argument` as a link, a `file://` URL or an absolute path. The file is
/// opened read-only here, so the portal sees exactly what this application
/// can read.
fn target(argument: &OsString) -> Result<Target, String> {
    let bytes = argument.as_encoded_bytes();
    let path = if bytes.first() == Some(&b'/') {
        argument.clone()
    } else {
        let text = argument.to_str().ok_or("the argument is not UTF-8")?;
        let scheme = text.split_once(':').map(|(scheme, _)| scheme);
        match scheme {
            Some(scheme)
                if scheme.eq_ignore_ascii_case("http")
                    || scheme.eq_ignore_ascii_case("https")
                    || scheme == "td-mux" =>
            {
                return Ok(Target::Link(text.to_string()))
            }
            Some(scheme) if scheme.eq_ignore_ascii_case("file") => file_url_path(text)?,
            _ => return Err(USAGE.into()),
        }
    };
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK | O_NOCTTY)
        .open(&path)
        .map_err(|e| format!("cannot open the file: {e}"))?;
    if !file
        .metadata()
        .map_err(|e| format!("cannot inspect the file: {e}"))?
        .is_file()
    {
        return Err("only a regular file can be opened".into());
    }
    Ok(Target::File(file))
}

/// The absolute local path a `file:` URL names: an empty or `localhost`
/// authority, then the percent-decoded path.
fn file_url_path(url: &str) -> Result<OsString, String> {
    let rest = url.get(5..).ok_or("not a file URL")?;
    let rest = rest.strip_prefix("//").ok_or("not a local file URL")?;
    let path = match rest.get(..9).zip(rest.get(9..)) {
        Some((host, path)) if host.eq_ignore_ascii_case("localhost") => path,
        _ => rest,
    };
    if !path.starts_with('/') {
        return Err("not a local file URL".into());
    }
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let mut decoded = Vec::with_capacity(path.len());
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            decoded.push(byte);
            continue;
        }
        let (Some(high), Some(low)) = (bytes.next().and_then(hex), bytes.next().and_then(hex))
        else {
            return Err("the file URL has a malformed escape".into());
        };
        decoded.push(high << 4 | low);
    }
    if decoded.contains(&0) {
        return Err("the file URL names a NUL".into());
    }
    Ok(OsString::from_vec(decoded))
}

fn hex(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

/// The browser asked for, if any, and the one thing to open.
fn arguments(arguments: &[OsString]) -> Result<(Option<&'static str>, &OsString), String> {
    match arguments {
        [argument] => Ok((None, argument)),
        [flag, handler, argument] if flag == "--with" => {
            let handler = match handler.to_str() {
                Some("firefox") => "firefox",
                Some("web") => "web",
                Some("pdf") => "pdf",
                _ => return Err(USAGE.into()),
            };
            Ok((Some(handler), argument))
        }
        _ => Err(USAGE.into()),
    }
}

fn run(arguments: Vec<OsString>) -> Result<Outcome, String> {
    let (handler, argument) = self::arguments(&arguments)?;
    let target = target(argument)?;
    if matches!(target, Target::File(_)) && handler == Some("web") {
        return Err("td-web opens links, not files".into());
    }
    if !matches!(target, Target::File(_)) && handler == Some("pdf") {
        return Err("td-pdf-view opens files, not links".into());
    }
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS")
        .map_err(|_| "no session bus in this environment")?;
    let uid = fs::metadata("/proc/self")
        .map_err(|e| format!("cannot identify this process: {e}"))?
        .uid();
    open(
        &bus_path(&address)?,
        uid,
        &target,
        handler,
        Instant::now()
            .checked_add(DEADLINE)
            .ok_or("deadline overflow")?,
    )
}

/// The one absolute `unix:path=` socket a session bus address names.
fn bus_path(address: &str) -> Result<PathBuf, String> {
    bus_client::unix_path(address)
        .map(PathBuf::from)
        .ok_or_else(|| "td-open needs one absolute unix:path session bus".into())
}

/// Hands `target` to the portal and waits for its answer
/// (td-busd/src/portal_open.rs); a file's descriptor rides on the one
/// write this program makes with one attached.
fn open(
    bus: &Path,
    uid: u32,
    target: &Target,
    handler: Option<&str>,
    deadline: Instant,
) -> Result<Outcome, String> {
    let request = portal_open::Request {
        bus,
        uid,
        token: TOKEN,
        handler,
        deadline,
        connect_thread: Some("td-open-connect"),
    };
    let mut frame = [0u8; portal_open::MAX_FRAME];
    let mut refusal = [0u8; MAX_REFUSAL];
    let opened = match target {
        Target::Link(link) => portal_open::open(
            &request,
            portal_open::Target::Link(link),
            &mut frame,
            &mut refusal,
        ),
        Target::File(file) => portal_open::open(
            &request,
            portal_open::Target::File(&mut |stream: &UnixStream, bytes: &[u8]| {
                sys::send_with_fd(stream, bytes, file.as_raw_fd())
            }),
            &mut frame,
            &mut refusal,
        ),
    };
    Err(match opened {
        Ok(()) => return Ok(Outcome::Opened),
        Err(Failure::NoBrowser) => {
            let browser = match handler {
                Some("web") => "td-web",
                _ => "Firefox",
            };
            return Ok(Outcome::NotRunning(browser));
        }
        Err(Failure::TimedOut) => "the portal did not answer in time".into(),
        Err(Failure::Local(why)) => why.into(),
        Err(Failure::Refused(used)) => {
            String::from_utf8_lossy(refusal.get(..used).unwrap_or_default()).into_owned()
        }
        Err(Failure::Response(1)) => "the request was cancelled".into(),
        Err(Failure::Response(_)) => "the portal could not open it".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixListener;
    use std::thread;
    use wire::{Endian, Value};

    const BUS: &str = "org.freedesktop.DBus";
    const PORTAL: &str = "org.freedesktop.portal.Desktop";
    const OPEN_URI: &str = "org.freedesktop.portal.OpenURI";
    const REQUEST: &str = "org.freedesktop.portal.Request";

    #[test]
    fn the_bus_is_one_absolute_unix_path() {
        assert_eq!(
            bus_path("unix:path=/run/user/1000/bus").unwrap(),
            PathBuf::from("/run/user/1000/bus")
        );
        for address in [
            "",
            "unix:abstract=/tmp/x",
            "unix:path=relative",
            "unix:path=/a,guid=1",
            "unix:path=/a;unix:path=/b",
            "tcp:host=localhost",
        ] {
            assert!(bus_path(address).is_err(), "{address}");
        }
    }

    #[test]
    fn the_request_path_is_the_portals_caller_derived_handle() {
        let mut buffer = [0u8; 128];
        assert_eq!(
            portal_open::request_path(":1.42", TOKEN, &mut buffer).unwrap(),
            "/org/freedesktop/portal/desktop/request/1_42/td_open"
        );
        assert!(portal_open::request_path("1.42", TOKEN, &mut buffer).is_none());
        assert!(portal_open::request_path(":1.42", TOKEN, &mut [0u8; 16]).is_none());
    }

    #[test]
    fn firefox_receives_only_the_portals_own_handoff_reason() {
        for (value, expected) in [("no-browser", 3u8), ("timed-out", 4), ("unknown", 1)] {
            let bytes = message::Builder::signal(Endian::Little, HANDLE, REQUEST, "Response")
                .serial(1)
                .body("ua{sv}", |w| {
                    w.uint32(2);
                    w.array("{sv}", |w| {
                        w.dict_entry(|w| {
                            w.string("td.failure")?;
                            w.variant("s", |w| w.string(value))
                        })
                    })
                })
                .unwrap()
                .encode()
                .unwrap();
            let (decoded, _) = message::decode(&bytes, 0).unwrap();
            let [Value::Uint32(code), Value::Array(result)] = decoded.args() else {
                panic!("response")
            };
            let failure = portal_open::response_failure(*code, result);
            assert_eq!(failure_status(&failure), ExitCode::from(expected));
            assert_eq!(
                failure_status(&portal_open::response_failure(1, result)),
                ExitCode::FAILURE
            );
        }
        assert_eq!(failure_status(&Failure::Refused(0)), ExitCode::FAILURE);
    }

    #[test]
    fn the_paired_web_opener_can_only_hand_http_links_to_firefox() {
        let list = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        for link in ["https://e.test", "HTTP://e.test", "HTTPS://e.test/a"] {
            assert_eq!(web_link(&list(&["--with", "firefox", link])), Some(link));
        }
        for args in [
            &["--with", "firefox", "/tmp/page"][..],
            &["--with", "web", "https://e.test"],
            &["--with", "firefox", "td-mux://tdbox2"],
            &["--with", "firefox", "file:///etc/profile"],
            &["https://e.test"],
        ] {
            assert_eq!(web_link(&list(args)), None);
        }
    }

    #[test]
    fn arguments_are_exactly_one_link() {
        assert_eq!(run(Vec::new()).unwrap_err(), USAGE);
        assert_eq!(run(vec!["a".into(), "b".into()]).unwrap_err(), USAGE);
        let list = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        let given = list(&["--with", "web", "https://e.example/"]);
        assert_eq!(
            arguments(&given).unwrap(),
            (Some("web"), &OsString::from("https://e.example/"))
        );
        let given = list(&["--with", "firefox", "https://e.example/"]);
        assert_eq!(arguments(&given).unwrap().0, Some("firefox"));
        for wrong in [
            &["--with", "chromium", "https://e.example/"][..],
            &["--with", "web"],
            &["--handler", "web", "https://e.example/"],
            &["https://e.example/", "--with", "web"],
        ] {
            assert_eq!(arguments(&list(wrong)).unwrap_err(), USAGE, "{wrong:?}");
        }
        // td-web opens no file.
        let path = std::env::current_exe().unwrap();
        let given = vec!["--with".into(), "web".into(), path.into_os_string()];
        assert_eq!(run(given).unwrap_err(), "td-web opens links, not files");
        // td-pdf-view opens no link.
        let given = list(&["--with", "pdf", "https://e.example/a.pdf"]);
        assert_eq!(
            run(given).unwrap_err(),
            "td-pdf-view opens files, not links"
        );
        let given = list(&["--with", "pdf", "/tmp/a.pdf"]);
        assert_eq!(arguments(&given).unwrap().0, Some("pdf"));
    }

    /// `--with` names the browser in the request's `td.handler` option, beside
    /// its handle token; without it the option is absent.
    #[test]
    fn the_browser_asked_for_rides_in_the_options() {
        let handlers = |call: &[u8]| {
            let (call, _) = message::decode(call, 0).unwrap();
            let [_, _, Value::Array(options)] = call.args() else {
                panic!("OpenURI carries a parent, the link and options");
            };
            options
                .values(8)
                .unwrap()
                .iter()
                .filter_map(|entry| {
                    let pair = entry.as_seq()?.values(2).ok()?;
                    let [Value::Str(key), Value::Variant(value)] = pair.as_slice() else {
                        return None;
                    };
                    let values = value.values(1).ok()?;
                    let text = values.first()?.as_str()?;
                    Some(format!("{key}={text}"))
                })
                .collect::<Vec<_>>()
        };
        let (socket, worker) = broker("with-web", request(vec![(":1.2", 0)], false));
        let target = link("https://example.org/a");
        open(&socket, 1000, &target, Some("web"), deadline()).unwrap();
        let call = finish(&socket, worker);
        assert_eq!(handlers(&call), ["handle_token=td_open", "td.handler=web"]);
        let (socket, worker) = broker("without", request(vec![(":1.2", 0)], false));
        open(&socket, 1000, &target, None, deadline()).unwrap();
        let call = finish(&socket, worker);
        assert_eq!(handlers(&call), ["handle_token=td_open"]);
    }

    /// One message to the client, as the broker would forward it.
    fn frame(
        builder: message::Builder<'_>,
        sender: &str,
        serial: u32,
        signature: &str,
        fill: impl FnOnce(&mut wire::Writer) -> Result<(), wire::WireError>,
    ) -> Vec<u8> {
        builder
            .sender(sender)
            .destination(":1.5")
            .serial(serial)
            .body(signature, fill)
            .unwrap()
            .encode()
            .unwrap()
    }

    /// One call, with whatever descriptors arrived with its first bytes,
    /// read back to their contents.
    fn read_call_with(stream: &mut UnixStream) -> (Vec<u8>, u32, String, Vec<Vec<u8>>) {
        let mut head = [0u8; 16];
        let mut have = 0;
        let mut files = Vec::new();
        while have < head.len() {
            let received = sys::recv_with_fds(stream, &mut head[have..]).unwrap();
            assert!(received.count > 0, "the client closed");
            have += received.count;
            for fd in received.fds {
                let mut file = sys::take_received(fd).unwrap();
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).unwrap();
                files.push(bytes);
            }
        }
        let total = message::frame_len(&head).unwrap().unwrap();
        let mut bytes = head.to_vec();
        bytes.resize(total, 0);
        stream.read_exact(&mut bytes[16..]).unwrap();
        let (call, _) = message::decode(&bytes, files.len() as u32).unwrap();
        let member = call.fields.member.unwrap().to_string();
        let serial = call.serial;
        (bytes, serial, member, files)
    }

    fn read_call(stream: &mut UnixStream) -> (Vec<u8>, u32, String) {
        let mut head = [0u8; 16];
        stream.read_exact(&mut head).unwrap();
        let total = message::frame_len(&head).unwrap().unwrap();
        let mut bytes = head.to_vec();
        bytes.resize(total, 0);
        stream.read_exact(&mut bytes[16..]).unwrap();
        let (call, _) = message::decode(&bytes, 0).unwrap();
        let member = call.fields.member.unwrap().to_string();
        let serial = call.serial;
        (bytes, serial, member)
    }

    const HANDLE: &str = "/org/freedesktop/portal/desktop/request/1_5/td_open";

    /// How the fake portal answers OpenURI.
    enum Answer {
        /// Its reply names `path`, and `responses` follow as (sender, code)
        /// Response signals, before the reply when `signals_first`.
        Request {
            path: &'static str,
            responses: Vec<(&'static str, u32)>,
            signals_first: bool,
        },
        /// The bus refuses the call for a portal that left.
        BusError,
    }

    /// A broker and portal in one: answers the client's setup and then its
    /// OpenURI as `answer` says. Returns the OpenURI call it received.
    fn broker(name: &str, answer: Answer) -> (PathBuf, thread::JoinHandle<Vec<u8>>) {
        broker_receiving(name, answer, Default::default())
    }

    /// As `broker`, keeping the contents of the descriptors the open call
    /// carried in `received`.
    fn broker_receiving(
        name: &str,
        answer: Answer,
        received: std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    ) -> (PathBuf, thread::JoinHandle<Vec<u8>>) {
        let root = std::env::temp_dir().join(format!("td-open-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        let socket = root.join("bus");
        let listener = UnixListener::bind(&socket).unwrap();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut auth = Vec::new();
            let mut byte = [0u8; 1];
            while !auth.ends_with(b"\r\n") {
                stream.read_exact(&mut byte).unwrap();
                auth.push(byte[0]);
            }
            assert!(auth.starts_with(b"\0AUTH EXTERNAL "));
            stream
                .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
                .unwrap();
            let mut line = Vec::new();
            while !line.ends_with(b"\r\n") {
                stream.read_exact(&mut byte).unwrap();
                line.push(byte[0]);
            }
            // As td-busd, descriptors cross only after negotiation; a plain
            // read drops them and the call's declared count then fails.
            let negotiated = line == b"NEGOTIATE_UNIX_FD\r\n";
            if negotiated {
                stream.write_all(b"AGREE_UNIX_FD\r\n").unwrap();
                let mut begin = [0u8; 7];
                stream.read_exact(&mut begin).unwrap();
                assert_eq!(&begin, b"BEGIN\r\n");
            } else {
                assert_eq!(line, b"BEGIN\r\n");
            }
            for (member, owner) in [("Hello", ":1.5"), ("GetNameOwner", ":1.2")] {
                let (_, serial, called) = read_call(&mut stream);
                assert_eq!(called, member);
                let reply = message::Builder::method_return(Endian::Little, serial);
                stream
                    .write_all(&frame(reply, BUS, 1, "s", |w| w.string(owner)))
                    .unwrap();
            }
            let (open_call, serial, member, files) = if negotiated {
                read_call_with(&mut stream)
            } else {
                let (call, serial, member) = read_call(&mut stream);
                (call, serial, member, Vec::new())
            };
            assert_eq!(negotiated, member == "OpenFile", "{member}");
            assert!(member == "OpenURI" || member == "OpenFile", "{member}");
            *received.lock().unwrap() = files;
            let (path, responses, signals_first) = match answer {
                Answer::BusError => {
                    let error = message::Builder::error(
                        Endian::Little,
                        "org.freedesktop.DBus.Error.NoReply",
                        serial,
                    );
                    let bytes = frame(error, BUS, 3, "s", |w| w.string("the portal left"));
                    stream.write_all(&bytes).unwrap();
                    return open_call;
                }
                Answer::Request {
                    path,
                    responses,
                    signals_first,
                } => (path, responses, signals_first),
            };
            let reply = message::Builder::method_return(Endian::Little, serial);
            let reply = frame(reply, ":1.2", 4, "o", |w| w.object_path(path));
            if !signals_first {
                stream.write_all(&reply).unwrap();
            }
            for (index, (sender, code)) in responses.into_iter().enumerate() {
                let signal = message::Builder::signal(Endian::Little, HANDLE, REQUEST, "Response");
                let bytes = frame(signal, sender, 10 + index as u32, "ua{sv}", |w| {
                    w.uint32(code & 0xff);
                    w.array("{sv}", |w| match code {
                        ABSENT => w.dict_entry(|w| {
                            w.string("td.failure")?;
                            w.variant("s", |w| w.string("no-browser"))
                        }),
                        _ => Ok(()),
                    })
                });
                if stream.write_all(&bytes).is_err() {
                    return open_call;
                }
            }
            if signals_first {
                let _ = stream.write_all(&reply);
            }
            open_call
        });
        (socket, worker)
    }

    /// A `Response` of 2 that says why.
    const ABSENT: u32 = 0x102;

    fn request(responses: Vec<(&'static str, u32)>, signals_first: bool) -> Answer {
        Answer::Request {
            path: HANDLE,
            responses,
            signals_first,
        }
    }

    fn link(text: &str) -> Target {
        Target::Link(text.into())
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    fn finish(socket: &Path, worker: thread::JoinHandle<Vec<u8>>) -> Vec<u8> {
        let call = worker.join().unwrap();
        let _ = fs::remove_dir_all(socket.parent().unwrap());
        call
    }

    #[test]
    fn the_link_goes_to_the_portal_and_its_success_is_the_answer() {
        let (socket, worker) = broker("success", request(vec![(":1.9", 2), (":1.2", 0)], false));
        open(
            &socket,
            1000,
            &link("https://example.org/a"),
            None,
            deadline(),
        )
        .unwrap();
        let call = finish(&socket, worker);
        let (call, _) = message::decode(&call, 0).unwrap();
        assert_eq!(call.fields.destination, Some(PORTAL));
        assert_eq!(call.fields.interface, Some(OPEN_URI));
        assert_eq!(call.fields.signature, Some("ssa{sv}"));
        let [Value::Str(""), Value::Str(link), Value::Array(_)] = call.args() else {
            panic!("OpenURI carries a parent, the link and options");
        };
        assert_eq!(*link, "https://example.org/a");
    }

    #[test]
    fn a_response_before_the_reply_is_still_the_answer() {
        let (socket, worker) = broker("first", request(vec![(":1.2", 0)], true));
        open(
            &socket,
            1000,
            &link("https://example.org/a"),
            None,
            deadline(),
        )
        .unwrap();
        finish(&socket, worker);
    }

    #[test]
    fn a_failed_or_cancelled_response_is_an_error() {
        for (code, text) in [(2, "could not open"), (1, "cancelled")] {
            let (socket, worker) =
                broker(&format!("code{code}"), request(vec![(":1.2", code)], false));
            let error = open(
                &socket,
                1000,
                &link("https://example.org/"),
                None,
                deadline(),
            )
            .unwrap_err();
            assert!(error.contains(text), "{error}");
            finish(&socket, worker);
        }
    }

    #[test]
    fn a_browser_that_is_not_running_is_named_and_is_no_other_failure() {
        for (handler, browser) in [
            (None, "Firefox"),
            (Some("firefox"), "Firefox"),
            (Some("web"), "td-web"),
        ] {
            let (socket, worker) = broker("absent", request(vec![(":1.2", ABSENT)], false));
            let target = link("https://example.org/");
            let outcome = open(&socket, 1000, &target, handler, deadline());
            assert_eq!(outcome, Ok(Outcome::NotRunning(browser)));
            finish(&socket, worker);
        }
    }

    #[test]
    fn the_bus_answering_for_the_portal_fails_at_once() {
        let (socket, worker) = broker("bus", Answer::BusError);
        let error = open(
            &socket,
            1000,
            &link("https://example.org/"),
            None,
            deadline(),
        )
        .unwrap_err();
        assert_eq!(error, "org.freedesktop.DBus.Error.NoReply: the portal left");
        finish(&socket, worker);
    }

    #[test]
    fn a_reply_naming_another_request_fails_at_once() {
        let answer = Answer::Request {
            path: "/org/freedesktop/portal/desktop/request/1_5/other",
            responses: Vec::new(),
            signals_first: false,
        };
        let (socket, worker) = broker("other", answer);
        let started = Instant::now();
        let error = open(
            &socket,
            1000,
            &link("https://example.org/"),
            None,
            deadline(),
        )
        .unwrap_err();
        assert!(error.contains("another request"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(4));
        finish(&socket, worker);
    }

    #[test]
    fn a_silent_bus_is_bounded_by_the_deadline() {
        let root = std::env::temp_dir().join(format!("td-open-{}-silent", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        let socket = root.join("bus");
        let _listener = UnixListener::bind(&socket).unwrap();
        let error = open(
            &socket,
            1000,
            &link("https://example.org/"),
            None,
            Instant::now() + Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(error.contains("in time"), "{error}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_argument_is_a_link_a_file_url_or_an_absolute_path() {
        let root = std::env::temp_dir().join(format!("td-open-{}-target", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        let file = root.join("a report.pdf");
        fs::write(&file, b"pdf").unwrap();
        assert!(matches!(
            target(&"HTTPS://example.org/".into()),
            Ok(Target::Link(link)) if link == "HTTPS://example.org/"
        ));
        // The portal, which answers it, checks what is in it.
        assert!(matches!(
            target(&"td-mux://tdbox2/codex".into()),
            Ok(Target::Link(link)) if link == "td-mux://tdbox2/codex"
        ));
        let url = format!("file://{}", root.join("a%20report.pdf").display());
        assert!(matches!(target(&url.into()), Ok(Target::File(_))));
        let url = format!("file://localhost{}", root.join("a%20report.pdf").display());
        assert!(matches!(target(&url.into()), Ok(Target::File(_))));
        let url = format!(
            "FILE://LocalHost{}",
            root.join("a%20report%2Epdf").display()
        );
        assert!(matches!(target(&url.into()), Ok(Target::File(_))));
        // A FIFO with no writer is refused at once rather than waited on.
        // Anonymous pipes never wait, so only a named one shows this.
        let fifo = root.join("fifo");
        if std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|status| status.success())
        {
            let (sender, receiver) = std::sync::mpsc::channel();
            let path = fifo.clone();
            thread::spawn(move || {
                let _ = sender.send(target(&path.into()).is_err());
            });
            assert_eq!(receiver.recv_timeout(Duration::from_secs(5)), Ok(true));
        } else {
            eprintln!("SKIP: no mkfifo to make a named pipe");
        }
        assert!(matches!(target(&file.clone().into()), Ok(Target::File(_))));
        for refused in [
            "relative.pdf".to_string(),
            "file:relative".into(),
            "file://host/x".into(),
            "file://localhostx/y".into(),
            "FILE:/single-slash".into(),
            "file:///x%2".into(),
            "file:///x%00y".into(),
            "mailto:a@example.org".into(),
            root.display().to_string(),
            root.join("absent").display().to_string(),
        ] {
            assert!(target(&refused.clone().into()).is_err(), "{refused}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_goes_to_open_file_with_its_descriptor() {
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (socket, worker) =
            broker_receiving("file", request(vec![(":1.2", 0)], false), received.clone());
        let path = socket.parent().unwrap().join("attachment.pdf");
        fs::write(&path, b"%PDF attachment").unwrap();
        let Target::File(file) = target(&path.clone().into()).unwrap() else {
            panic!("a path is a file");
        };
        open(&socket, 1000, &Target::File(file), None, deadline()).unwrap();
        let call = finish(&socket, worker);
        let (call, _) = message::decode(&call, 1).unwrap();
        assert_eq!(call.fields.member, Some("OpenFile"));
        assert_eq!(call.fields.unix_fds, Some(1));
        assert_eq!(call.fields.signature, Some("sha{sv}"));
        assert!(matches!(
            call.args()[..],
            [Value::Str(""), Value::UnixFd(0), Value::Array(_)]
        ));
        assert_eq!(*received.lock().unwrap(), vec![b"%PDF attachment".to_vec()]);
    }

    #[test]
    fn the_descriptor_module_is_only_sent_through() {
        let source = include_str!("main.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert!(source.contains("#![deny(unsafe_code)]"));
        assert!(source.contains("#[path = \"../../td-secret/src/sys.rs\"]"));
        assert_eq!(source.matches("sys::send_with_fd(").count(), 1);
        for absent in [
            "sys::recv_with_fds(",
            "sys::take_received(",
            "sys::discard_received(",
            "from_raw_fd",
        ] {
            assert!(!source.contains(absent), "{absent}");
        }
        // Every `unsafe` in production source is the crate root's lint name.
        assert_eq!(source.matches("unsafe").count(), 1);
        assert_eq!(source.matches("unsafe_code").count(), 1);
        // The one send is the closure handed to the shared portal request,
        // which negotiates descriptor passing and invokes it once, for
        // OpenFile, and reaches no raw surface itself.
        assert_eq!(source.matches("portal_open::Target::File(").count(), 1);
        let shared = include_str!("../../td-busd/src/portal_open.rs");
        for absent in ["unsafe", "sys::", "from_raw_fd", "allow("] {
            assert!(!shared.contains(absent), "portal_open.rs: {absent}");
        }
        assert_eq!(shared.matches("NEGOTIATE_UNIX_FD").count(), 1);
        assert_eq!(shared.matches("send(&client.stream").count(), 1);
    }
}
