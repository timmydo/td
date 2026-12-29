//! Links to a terminal session on another machine, `td-mux://HOST/SESSION`
//! (DESIGN.md §7, "Links to a terminal session"): one the person followed or
//! typed goes to the desktop portal's `OpenURI`, which asks them on the
//! compositor's own card and opens the terminal. td-web connects to nothing
//! itself, learns no more than the answer, and logs no link.

use crate::link::{Target, SCHEME};
use crate::portal_open::{self, Failure, Request};
use crate::{bus_client, portal_open::Target as Handed};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MALFORMED: &str = "not a session's address: td-mux://HOST or td-mux://HOST/SESSION";
const NO_BUS: &str = "the session is not opened: td-web reaches no session bus";
const NO_MEMORY: &str = "the session is not opened: no memory left";
const REFUSED: &str = "the desktop refused the session's address";
/// The card is up for a minute at most, and the portal has its own bounds
/// before and after it.
pub const DEADLINE: Duration = Duration::from_secs(90);

/// The link that `text`, a typed address or a page's `href`, is, or what to
/// say of one that only begins so; none when it is another address. What
/// surrounds an address is dropped, as td-url drops it, and nothing else is
/// put right.
pub fn named(text: &str) -> Option<Result<&str, &'static str>> {
    let text = text.trim_matches(|c: char| c <= ' ');
    text.get(..SCHEME.len())
        .filter(|start| start.eq_ignore_ascii_case(SCHEME))?;
    Some(Target::parse(text).map(|_| text).ok_or(MALFORMED))
}

/// What came of a link.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Answer {
    /// The person agreed, and its terminal is on its way.
    Opened,
    /// The person did not agree.
    Cancelled,
    /// It was not asked, or not opened: why.
    Refused(&'static str),
}

/// Asks the person about a link and opens its session if they agree, on the
/// caller's thread and for as long as they take. A session bus that accepts
/// no connection can hold that thread past `DEADLINE`; it asks nothing then.
pub trait Opener: Send + Sync {
    fn open(&self, link: &str) -> Answer;
}

/// The opener of a window not yet told its session bus: it reaches none.
pub static NONE: Desktop = Desktop { path: None };

/// The desktop portal, reached over the session bus at `path`.
pub struct Desktop {
    path: Option<PathBuf>,
}

impl Desktop {
    pub fn firefox(&self, link: &str) -> Result<(), Failure> {
        let path = self.path.as_deref().ok_or(Failure::Local(NO_BUS))?;
        let uid = std::fs::metadata("/proc/self")
            .map_err(|_| Failure::Local(NO_BUS))?
            .uid();
        portal_open::firefox(path, uid, link, &mut [0u8; portal_open::MAX_FRAME])
    }

    /// The portal on the session bus `address` names, if a unix path.
    pub fn at(address: Option<&str>) -> Self {
        Self {
            path: address.and_then(bus_client::unix_path).map(PathBuf::from),
        }
    }
}

impl Opener for Desktop {
    fn open(&self, link: &str) -> Answer {
        match &self.path {
            Some(path) => ask(path, link, DEADLINE).unwrap_or_else(Answer::Refused),
            None => Answer::Refused(NO_BUS),
        }
    }
}

fn ask(bus: &Path, link: &str, within: Duration) -> Result<Answer, &'static str> {
    let uid = std::fs::metadata("/proc/self").map_err(|_| NO_BUS)?.uid();
    let admission = td_alloc::Alloc::UNLIMITED;
    let mut frame =
        td_alloc::filled_vec(&admission, portal_open::MAX_FRAME, 0u8).map_err(|_| NO_MEMORY)?;
    let request = Request {
        bus,
        uid,
        // Its connection asks no more than this.
        token: "td_web_session",
        handler: None,
        deadline: Instant::now()
            .checked_add(within)
            .ok_or("the session is not opened: the clock is at its end")?,
        // This thread is the window's to spare, and a helper would outlive
        // it on a stalled bus, one more at every link.
        connect_thread: None,
    };
    Ok(
        match portal_open::open(&request, Handed::Link(link), &mut frame, &mut []) {
            Ok(()) => Answer::Opened,
            Err(Failure::Response(1)) => Answer::Cancelled,
            // Another card is up, or the last was closed a moment ago.
            Err(Failure::Response(_)) => {
                Answer::Refused("the desktop did not open the session; try again in a minute")
            }
            Err(Failure::TimedOut) => Answer::Refused("the portal did not answer in time"),
            Err(Failure::Refused(_) | Failure::NoBrowser) => Answer::Refused(REFUSED),
            Err(Failure::Local(why)) => Answer::Refused(why),
        },
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;
    use crate::message::{self, Builder};
    use crate::wire::{Endian, Value};
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};

    #[test]
    fn only_the_shared_grammar_s_links_are_named() {
        for (text, link) in [
            ("td-mux://tdbox2/codex", "td-mux://tdbox2/codex"),
            ("td-mux://tdbox2", "td-mux://tdbox2"),
            (" \t\ntd-mux://a.b/c-d\r\n ", "td-mux://a.b/c-d"),
        ] {
            assert_eq!(named(text), Some(Ok(link)));
        }
        for text in [
            "TD-MUX://tdbox2/codex",
            "td-mux://",
            "td-mux://-oProxyCommand=x/y",
            "td-mux://me@tdbox2/codex",
            "td-mux://tdbox2:22/codex",
            "td-mux://tdbox2/codex/",
            "td-mux://tdbox2/co%64ex",
            "td-mux://tdbox2/codex\u{a0}",
        ] {
            assert_eq!(named(text), Some(Err(MALFORMED)), "{text:?}");
        }
        assert_eq!(named("td-mux://tdbox2/a b"), Some(Err(MALFORMED)));
        // Of a host by that name, and of another scheme.
        for other in ["td-mux:8080/x", "td-mux", "https://td-mux://a", ""] {
            assert_eq!(named(other), None, "{other}");
        }
    }

    fn frame(stream: &mut UnixStream) -> Vec<u8> {
        let mut bytes = vec![0; message::HEADER_LEN];
        stream.read_exact(&mut bytes).unwrap();
        let whole = message::frame_len(&bytes).unwrap().unwrap();
        let read = bytes.len();
        bytes.resize(whole, 0);
        stream.read_exact(bytes.get_mut(read..).unwrap()).unwrap();
        bytes
    }

    fn line(stream: &mut UnixStream) -> String {
        let mut line = Vec::new();
        while !line.ends_with(b"\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            line.extend(byte);
        }
        String::from_utf8(line).unwrap()
    }

    /// A bus with a portal on it, which takes one call and answers `code`.
    fn portal(
        listener: UnixListener,
        code: Option<u32>,
        firefox: bool,
        reason: Option<&str>,
    ) -> Vec<String> {
        let (mut stream, _) = listener.accept().unwrap();
        let mut nul = [1];
        stream.read_exact(&mut nul).unwrap();
        assert!(line(&mut stream).starts_with("AUTH EXTERNAL "));
        stream
            .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
            .unwrap();
        assert_eq!(line(&mut stream), "BEGIN\r\n");
        let mut asked = Vec::new();
        for serial in 1.. {
            let bytes = frame(&mut stream);
            let (call, _) = message::decode(&bytes, 0).unwrap();
            let reply = Builder::method_return(Endian::Little, call.serial)
                .serial(serial)
                .destination(":1.9");
            let (sender, name) = match call.fields.member.unwrap() {
                "Hello" => ("org.freedesktop.DBus", ":1.9"),
                "GetNameOwner" => ("org.freedesktop.DBus", ":1.5"),
                member => {
                    asked.push(member.to_string());
                    for arg in call.args() {
                        if let Value::Str(text) = arg {
                            asked.push(text.to_string());
                        }
                    }
                    let Some(code) = code else {
                        let refused = Builder::error(
                            Endian::Little,
                            "org.freedesktop.DBus.Error.InvalidArgs",
                            call.serial,
                        );
                        let refused = refused.serial(serial).sender(":1.5").destination(":1.9");
                        stream.write_all(&refused.encode().unwrap()).unwrap();
                        return asked;
                    };
                    let path = if firefox {
                        assert!(bytes.windows(10).any(|b| b == b"td.handler"));
                        assert!(bytes.windows(7).any(|b| b == b"firefox"));
                        "/org/freedesktop/portal/desktop/request/1_9/td_web_firefox"
                    } else {
                        "/org/freedesktop/portal/desktop/request/1_9/td_web_session"
                    };
                    let reply = reply
                        .sender(":1.5")
                        .body("o", |writer| writer.object_path(path))
                        .unwrap();
                    stream.write_all(&reply.encode().unwrap()).unwrap();
                    let response = Builder::signal(
                        Endian::Little,
                        path,
                        "org.freedesktop.portal.Request",
                        "Response",
                    )
                    .serial(serial + 1)
                    .sender(":1.5")
                    .destination(":1.9")
                    .body("ua{sv}", |writer| {
                        writer.uint32(code);
                        writer.array("{sv}", |w| {
                            if let Some(why) = reason {
                                w.dict_entry(|w| {
                                    w.string("td.failure")?;
                                    w.variant("s", |w| w.string(why))
                                })?;
                            }
                            Ok(())
                        })
                    })
                    .unwrap();
                    stream.write_all(&response.encode().unwrap()).unwrap();
                    return asked;
                }
            };
            let reply = reply
                .sender(sender)
                .body("s", |writer| writer.string(name))
                .unwrap();
            stream.write_all(&reply.encode().unwrap()).unwrap();
        }
        asked
    }

    /// A bus that never accepts is given up at the deadline, and a connect
    /// that comes after it asks nothing.
    #[test]
    fn a_stalled_bus_is_given_up_and_asked_nothing_late() {
        let dir = td_fs::TempDir::new("td-web-session-link").unwrap();
        let path = dir.path().join("bus");
        let listener = UnixListener::bind(&path).unwrap();
        let late = Ok(Answer::Refused("the portal did not answer in time"));
        let link = "td-mux://tdbox2/codex";
        assert_eq!(ask(&path, link, Duration::from_millis(50)), late);
        assert_eq!(ask(&path, link, Duration::ZERO), late);
        let mut said = Vec::new();
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut text = String::new();
            stream.read_to_string(&mut text).unwrap();
            said.push(text);
        }
        assert!(
            said.first().unwrap().starts_with("\0AUTH EXTERNAL "),
            "{said:?}"
        );
        assert!(!said.first().unwrap().contains("BEGIN"), "{said:?}");
        assert_eq!(said.last().unwrap(), "");
    }

    #[test]
    fn firefox_uses_the_host_bus_without_a_packaged_opener() {
        for (code, reason, expected) in [
            (0, None, Ok(())),
            (2, Some("no-browser"), Err(Failure::NoBrowser)),
            (2, Some("timed-out"), Err(Failure::TimedOut)),
            (2, Some("unknown"), Err(Failure::Response(2))),
            (1, Some("no-browser"), Err(Failure::Response(1))),
        ] {
            let dir = td_fs::TempDir::new("td-web-firefox-link").unwrap();
            let path = dir.path().join("bus");
            let listener = UnixListener::bind(&path).unwrap();
            let server = std::thread::spawn(move || portal(listener, Some(code), true, reason));
            let address = format!("unix:path={}", path.display());
            let desktop = Desktop::at(Some(&address));
            let link = "https://example.org/news#here";
            assert_eq!(desktop.firefox(link), expected);
            assert_eq!(server.join().unwrap(), ["OpenURI", "", link]);
        }
    }

    /// The portal gets the link and no word of a page's, and the window
    /// learns yes, no or that it was not opened.
    #[test]
    fn the_portal_is_asked_for_the_link_alone_and_its_answer_told() {
        for (code, answer) in [
            (Some(0), Answer::Opened),
            (Some(1), Answer::Cancelled),
            (
                Some(2),
                Answer::Refused("the desktop did not open the session; try again in a minute"),
            ),
            (None, Answer::Refused(REFUSED)),
        ] {
            let dir = td_fs::TempDir::new("td-web-session-link").unwrap();
            let path = dir.path().join("bus");
            let listener = UnixListener::bind(&path).unwrap();
            let bus = std::thread::spawn(move || portal(listener, code, false, None));
            let address = format!("unix:path={}", path.display());
            let desktop = Desktop::at(Some(&address));
            assert_eq!(desktop.open("td-mux://tdbox2/codex"), answer);
            assert_eq!(
                bus.join().unwrap(),
                ["OpenURI", "", "td-mux://tdbox2/codex"]
            );
        }
        assert_eq!(NONE.open("td-mux://tdbox2"), Answer::Refused(NO_BUS));
    }
}
