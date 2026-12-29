//! Links other programs open in td-web (DESIGN.md §7): with `WEB_LINKS_FROM`
//! set to `portal`, as td's `web` application sets it, td-web holds a name
//! under its `org.td.web.*` grant on the session bus and takes
//! `OpenURL(s)` at `/org/td/web` from the desktop portal alone, through the
//! portal intake td-busd's source keeps for an application's intake
//! (`portal_intake.rs`): each call's sender must be the bus's present owner
//! of `org.freedesktop.portal.Desktop`, which the broker reserves to
//! td-portal. The portal chooses td-web per request and authenticates it
//! by its broker credentials before calling (applications/portals.md,
//! OpenURI); this side refuses every other caller, the login user's own
//! unjailed processes included. A link taken goes to the window, which
//! opens it as a typed address, its cookies sent as another site's link
//! sends them.

use crate::message::Message;
use crate::portal_intake::{self, Refusal, Serves, Spec, INVALID_ARGS, UNKNOWN_METHOD};
use crate::wire::Value;
use std::ffi::OsStr;
use std::sync::mpsc::Receiver;

/// The setting that turns the intake on, and its one value.
pub const SETTING: &str = "WEB_LINKS_FROM";
const FROM_PORTAL: &str = "portal";
/// Where the portal finds td-web: names under the grant's base, the object
/// and the method.
pub const NAME_BASE: &str = "org.td.web";
pub const PATH: &str = "/org/td/web";
pub const INTERFACE: &str = "org.td.web";
pub const MEMBER: &str = "OpenURL";
/// The portal's own link bound (td-portal/src/open_uri.rs).
pub(crate) const MAX_URL_BYTES: usize = 8192;

static SPEC: Spec = Spec {
    program: "td-web",
    intake: "links",
    thread: "td-web-links",
    connect: "td-web-links-connect",
    name_base: NAME_BASE,
    not_portal: "td-web takes links from the desktop portal alone",
    portal_unknown: "td-web could not ask the bus who the portal is: ask again",
    busy: "td-web is busy: ask again",
    full: "td-web has links waiting: ask again",
    closed: "td-web's window has closed",
};

static SERVES: Serves<String> = Serves {
    check: asked,
    take: taken,
};

/// Starts taking links when `setting` asks for it and `address` names a
/// unix-path bus: the window's end of the links taken, else none. A bus
/// that cannot be reached or refuses every name is said on stderr; td-web
/// runs on without links.
pub fn start(
    admission: td_alloc::Alloc,
    setting: Option<&OsStr>,
    address: Option<&str>,
) -> Option<Receiver<String>> {
    if setting != Some(OsStr::new(FROM_PORTAL)) {
        return None;
    }
    portal_intake::start(admission, address, &SPEC, &SERVES)
}

/// What a call to td-web asks: `OpenURL` with one `http` or `https` link
/// as the portal admits it; any other member of td-web's is unknown.
fn asked(call: &Message<'_>) -> Result<(), Refusal> {
    let fields = &call.fields;
    if fields.path != Some(PATH)
        || fields.interface != Some(INTERFACE)
        || fields.member != Some(MEMBER)
    {
        return Err((UNKNOWN_METHOD, "td-web serves OpenURL alone"));
    }
    match (fields.signature, call.args()) {
        (Some("s"), [Value::Str(url)]) if link(url) => Ok(()),
        _ => Err((INVALID_ARGS, "OpenURL takes one http or https link")),
    }
}

/// The link of a call `asked` admitted, for the window.
fn taken(admission: &td_alloc::Alloc, call: &Message<'_>) -> Result<String, portal_intake::Error> {
    match call.args() {
        [Value::Str(url)] => {
            td_alloc::string_in(admission, url).map_err(|_| "no memory for a link")
        }
        _ => Err("an admitted call lost its link"),
    }
}

/// Whether `url` is a link the window is handed: `http://` or `https://`
/// in any case, no whitespace or control character, within the portal's
/// bound, as the portal admits a link. The window reads it as a typed
/// address, which td-url encodes or refuses further.
pub(crate) fn link(url: &str) -> bool {
    let scheme = url.split_once("://").map(|(scheme, _)| scheme);
    url.len() <= MAX_URL_BYTES
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
        && scheme.is_some_and(|s| s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;
    use crate::message::{self, Builder, MessageType};
    use crate::portal_intake::{
        Error, ACCESS_DENIED, BUS, DO_NOT_QUEUE, FAILED, LIMITS, MAX_FRAME, MAX_UNRELATED, PORTAL,
        PRIMARY_OWNER, WAITING,
    };
    use crate::wire::Endian;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;
    use std::thread;

    /// The intake as td-web runs it, over a stream a test plays the bus on.
    fn run(
        admission: td_alloc::Alloc,
        stream: UnixStream,
        uid: u32,
        pid: u32,
        links: &mpsc::SyncSender<String>,
    ) -> Result<(), Error> {
        portal_intake::run(admission, stream, uid, pid, &SPEC, &SERVES, links)
    }

    const PORTAL_UNIQUE: &str = ":1.5";
    const WEB_UNIQUE: &str = ":1.9";
    const EXISTS: u32 = 3;

    /// The broker's end: reads td-web's frames and answers them.
    struct Broker {
        stream: UnixStream,
        serial: u32,
    }

    impl Broker {
        fn line(&mut self) -> String {
            let mut line = Vec::new();
            let mut byte = [0u8; 1];
            loop {
                self.stream.read_exact(&mut byte).unwrap();
                if byte[0] == b'\n' {
                    return String::from_utf8(line).unwrap();
                }
                line.push(byte[0]);
            }
        }

        fn frame(&mut self) -> Vec<u8> {
            let mut head = [0u8; 16];
            self.stream.read_exact(&mut head).unwrap();
            let total = message::frame_len(&head).unwrap().unwrap();
            let mut bytes = head.to_vec();
            bytes.resize(total, 0);
            self.stream.read_exact(&mut bytes[16..]).unwrap();
            bytes
        }

        fn send(&mut self, builder: Builder<'_>) {
            self.serial += 1;
            let frame = builder.serial(self.serial).encode().unwrap();
            self.stream.write_all(&frame).unwrap();
        }

        /// Reads td-web's next call to the bus, `member`, and answers it
        /// with a string, or as an error when none: the call it read.
        fn answer(&mut self, member: &str, body: Option<&str>) -> Vec<u8> {
            let frame = self.frame();
            let (call, _) = message::decode(&frame, 0).unwrap();
            assert_eq!(call.fields.member, Some(member));
            assert_eq!(call.fields.destination, Some(BUS));
            self.reply_to(call.serial, body);
            frame
        }

        fn reply_to(&mut self, serial: u32, body: Option<&str>) {
            let reply = match body {
                Some(text) => Builder::method_return(Endian::Little, serial)
                    .sender(BUS)
                    .destination(WEB_UNIQUE)
                    .body("s", |writer| writer.string(text))
                    .unwrap(),
                None => Builder::error(
                    Endian::Little,
                    "org.freedesktop.DBus.Error.NameHasNoOwner",
                    serial,
                )
                .sender(BUS)
                .destination(WEB_UNIQUE),
            };
            self.send(reply);
        }

        /// Reads td-web's request for a name and answers `code`: the name.
        fn name(&mut self, code: u32) -> String {
            let frame = self.frame();
            let (call, _) = message::decode(&frame, 0).unwrap();
            assert_eq!(call.fields.member, Some("RequestName"));
            assert_eq!(call.args()[1].as_u32(), Some(DO_NOT_QUEUE));
            self.grant_name(call.serial, code);
            call.args()[0].as_str().unwrap().to_string()
        }

        fn grant_name(&mut self, serial: u32, code: u32) {
            let reply = Builder::method_return(Endian::Little, serial)
                .sender(BUS)
                .destination(WEB_UNIQUE)
                .body("u", |writer| {
                    writer.uint32(code);
                    Ok(())
                })
                .unwrap();
            self.send(reply);
        }

        /// The handshake and Hello, as a broker gives them.
        fn hello(&mut self) {
            assert!(self.line().starts_with("\0AUTH EXTERNAL "));
            self.stream
                .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
                .unwrap();
            assert_eq!(self.line(), "BEGIN\r");
            self.answer("Hello", Some(WEB_UNIQUE));
        }

        /// Hello and the first name given: the name.
        fn open(&mut self) -> String {
            self.hello();
            self.name(PRIMARY_OWNER)
        }

        fn call(sender: &str, url: &str) -> Builder<'static> {
            let url = url.to_string();
            let sender = sender.to_string();
            Builder::method_call(Endian::Little, PATH, Some(INTERFACE), MEMBER)
                .sender(Box::leak(sender.into_boxed_str()))
                .destination(WEB_UNIQUE)
                .body("s", move |writer| writer.string(&url))
                .unwrap()
        }

        /// A call to td-web from `sender`, and td-web's reply frame once
        /// it has asked the bus who the portal is (`portal`, or nobody).
        fn open_url(&mut self, sender: &str, url: &str, portal: Option<&str>) -> Vec<u8> {
            self.send(Self::call(sender, url));
            if link(url) {
                let asked = self.answer("GetNameOwner", portal);
                let (asked, _) = message::decode(&asked, 0).unwrap();
                assert_eq!(asked.args()[0].as_str(), Some(PORTAL));
            }
            self.frame()
        }
    }

    fn started() -> (
        Broker,
        Receiver<String>,
        thread::JoinHandle<Result<(), Error>>,
    ) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (links, window) = mpsc::sync_channel(WAITING);
        let worker =
            thread::spawn(move || run(td_alloc::Alloc::UNLIMITED, theirs, 1000, 42, &links));
        let broker = Broker {
            stream: ours,
            serial: 0,
        };
        (broker, window, worker)
    }

    fn kind_and_error(frame: &[u8]) -> (MessageType, Option<String>) {
        let (reply, _) = message::decode(frame, 0).unwrap();
        (reply.kind, reply.fields.error_name.map(str::to_string))
    }

    /// The portal's link reaches the window and is answered; td-web holds
    /// its name under the grant's base.
    #[test]
    fn the_portals_link_reaches_the_window() {
        let (mut broker, window, _worker) = started();
        assert_eq!(broker.open(), "org.td.web.p42");
        let reply = broker.open_url(PORTAL_UNIQUE, "https://e.example/a", Some(PORTAL_UNIQUE));
        assert_eq!(kind_and_error(&reply), (MessageType::MethodReturn, None));
        assert_eq!(window.try_recv().unwrap(), "https://e.example/a");
    }

    /// A name by the pid held already, td-web asks for one by its unique
    /// name; with neither given, the intake ends.
    #[test]
    fn a_held_name_is_passed_for_the_unique_one() {
        let (mut broker, window, _worker) = started();
        broker.hello();
        assert_eq!(broker.name(EXISTS), "org.td.web.p42");
        assert_eq!(broker.name(PRIMARY_OWNER), "org.td.web.u1_9");
        let reply = broker.open_url(PORTAL_UNIQUE, "https://e.example/a", Some(PORTAL_UNIQUE));
        assert_eq!(kind_and_error(&reply).0, MessageType::MethodReturn);
        assert!(window.try_recv().is_ok());
        let (mut broker, _window, worker) = started();
        broker.hello();
        broker.name(EXISTS);
        broker.name(EXISTS);
        assert_eq!(
            worker.join().unwrap(),
            Err("the bus gave the program none of its names")
        );
    }

    /// Any caller but the portal's present owner is refused, the login
    /// user's own processes as much as another's, and while no portal
    /// runs, every caller; nothing reaches the window.
    #[test]
    fn a_caller_other_than_the_portal_is_refused() {
        let (mut broker, window, _worker) = started();
        broker.open();
        for (sender, portal) in [(":1.7", Some(PORTAL_UNIQUE)), (PORTAL_UNIQUE, None)] {
            let reply = broker.open_url(sender, "https://e.example/a", portal);
            assert_eq!(
                kind_and_error(&reply),
                (MessageType::Error, Some(ACCESS_DENIED.to_string()))
            );
        }
        assert!(window.try_recv().is_err());
    }

    /// A reply to td-web's question that the bus did not send is passed
    /// over: a peer cannot answer for the bus who the portal is.
    #[test]
    fn a_forged_answer_is_passed_over() {
        let (mut broker, window, _worker) = started();
        broker.open();
        broker.send(Broker::call(":1.7", "https://e.example/a"));
        let asked = broker.frame();
        let (asked, _) = message::decode(&asked, 0).unwrap();
        assert_eq!(asked.fields.member, Some("GetNameOwner"));
        let forged = Builder::method_return(Endian::Little, asked.serial)
            .sender(":1.7")
            .destination(WEB_UNIQUE)
            .body("s", |writer| writer.string(":1.7"))
            .unwrap();
        broker.send(forged);
        broker.reply_to(asked.serial, Some(PORTAL_UNIQUE));
        assert_eq!(
            kind_and_error(&broker.frame()).1.as_deref(),
            Some(ACCESS_DENIED)
        );
        assert!(window.try_recv().is_err());
    }

    /// A call that arrives while td-web asks the bus about another waits
    /// and is answered after it, both links reaching the window.
    #[test]
    fn a_call_during_a_question_waits_its_turn() {
        let (mut broker, window, _worker) = started();
        broker.open();
        broker.send(Broker::call(PORTAL_UNIQUE, "https://e.example/1"));
        let asked = broker.frame();
        let (asked, _) = message::decode(&asked, 0).unwrap();
        broker.send(Broker::call(PORTAL_UNIQUE, "https://e.example/2"));
        broker.reply_to(asked.serial, Some(PORTAL_UNIQUE));
        assert_eq!(kind_and_error(&broker.frame()).0, MessageType::MethodReturn);
        broker.answer("GetNameOwner", Some(PORTAL_UNIQUE));
        assert_eq!(kind_and_error(&broker.frame()).0, MessageType::MethodReturn);
        assert_eq!(window.try_recv().unwrap(), "https://e.example/1");
        assert_eq!(window.try_recv().unwrap(), "https://e.example/2");
    }

    #[test]
    fn link_intake_spends_its_own_allowance() {
        let url = "https://e.example/link";
        for attempts in 0..64 {
            let (stream, peer) = UnixStream::pair().unwrap();
            let mut broker = Broker {
                stream: peer,
                serial: 0,
            };
            broker.stream.write_all(b"OK test\r\n").unwrap();
            broker.reply_to(1, Some(WEB_UNIQUE));
            broker.grant_name(2, PRIMARY_OWNER);
            broker.send(Broker::call(PORTAL_UNIQUE, url));
            broker.reply_to(3, Some(PORTAL_UNIQUE));
            broker.stream.shutdown(std::net::Shutdown::Write).unwrap();
            let (links, window) = mpsc::sync_channel(WAITING);
            let result = run(td_alloc::Alloc::new(attempts), stream, 1000, 42, &links);
            if let Ok(link) = window.try_recv() {
                assert!(attempts > 0);
                assert_eq!(link, url);
                assert_eq!(result, Err("the session bus closed"));
                return;
            }
            assert!(
                matches!(
                    result,
                    Err("no memory for a bus frame"
                        | "no memory for the unique name"
                        | "no memory for the bus name"
                        | "no memory for a link")
                ),
                "{result:?}"
            );
        }
        panic!("link never admitted");
    }

    #[test]
    fn a_full_waiting_queue_refuses_the_fifth_then_drains_in_order() {
        let (mut broker, window, _worker) = started();
        broker.open();
        broker.send(Broker::call(PORTAL_UNIQUE, "https://e.example/first"));
        let asked = broker.frame();
        let (asked, _) = message::decode(&asked, 0).unwrap();
        broker.send(Broker::call(PORTAL_UNIQUE, "https://e.example/second"));
        for _ in 1..=WAITING {
            broker.send(Broker::call(PORTAL_UNIQUE, "invalid"));
        }
        let last = broker.serial;
        let busy = broker.frame();
        let (reply, _) = message::decode(&busy, 0).unwrap();
        assert_eq!(reply.fields.reply_serial, Some(last));
        assert_eq!(reply.fields.error_name, Some(LIMITS));
        broker.reply_to(asked.serial, Some(PORTAL_UNIQUE));
        assert_eq!(kind_and_error(&broker.frame()).0, MessageType::MethodReturn);
        assert_eq!(window.recv().unwrap(), "https://e.example/first");
        // Checking the first queued caller opens one slot for a newer call.
        let owner = broker.frame();
        let (owner, _) = message::decode(&owner, 0).unwrap();
        assert_eq!(owner.fields.member, Some("GetNameOwner"));
        broker.send(Broker::call(PORTAL_UNIQUE, "invalid"));
        let newest = broker.serial;
        broker.reply_to(owner.serial, Some(PORTAL_UNIQUE));
        assert_eq!(kind_and_error(&broker.frame()).0, MessageType::MethodReturn);
        assert_eq!(window.recv().unwrap(), "https://e.example/second");
        for serial in (last - WAITING as u32 + 1..last).chain([newest]) {
            let frame = broker.frame();
            let (reply, _) = message::decode(&frame, 0).unwrap();
            assert_eq!(reply.fields.reply_serial, Some(serial));
            assert_eq!(reply.fields.error_name, Some(INVALID_ARGS));
        }
    }

    /// A burst of frames during td-web's question about the portal leaves
    /// the call refused, to be asked again, and the intake running: the
    /// bus's late answer is passed over.
    #[test]
    fn a_burst_during_a_question_is_borne() {
        let (mut broker, window, _worker) = started();
        broker.open();
        broker.send(Broker::call(PORTAL_UNIQUE, "https://e.example/first"));
        let asked = broker.frame();
        let (asked, _) = message::decode(&asked, 0).unwrap();
        for _ in 0..MAX_UNRELATED + 6 {
            let signal = Builder::signal(Endian::Little, "/x", "org.e.X", "Noise")
                .sender(":1.7")
                .destination(WEB_UNIQUE);
            broker.send(signal);
        }
        assert_eq!(kind_and_error(&broker.frame()).1.as_deref(), Some(FAILED));
        broker.reply_to(asked.serial, Some(PORTAL_UNIQUE));
        let reply = broker.open_url(PORTAL_UNIQUE, "https://e.example/b", Some(PORTAL_UNIQUE));
        assert_eq!(kind_and_error(&reply).0, MessageType::MethodReturn);
        assert_eq!(window.try_recv().unwrap(), "https://e.example/b");
    }

    /// A call that asks for no reply gets none; a frame past `MAX_FRAME`
    /// is read past and dropped, and the intake goes on.
    #[test]
    fn a_silent_call_and_an_oversized_frame_are_borne() {
        let (mut broker, window, _worker) = started();
        broker.open();
        broker.send(
            Broker::call(PORTAL_UNIQUE, "https://e.example/quiet")
                .flags(message::FLAG_NO_REPLY_EXPECTED),
        );
        broker.answer("GetNameOwner", Some(PORTAL_UNIQUE));
        let big = "a".repeat(MAX_FRAME + 1);
        let signal = Builder::signal(Endian::Little, "/x", "org.e.X", "Big")
            .sender(":1.7")
            .destination(WEB_UNIQUE)
            .body("s", |writer| writer.string(&big))
            .unwrap();
        broker.send(signal);
        // The next frame td-web writes is its question for the next call,
        // not a reply to the silent one.
        let reply = broker.open_url(PORTAL_UNIQUE, "https://e.example/b", Some(PORTAL_UNIQUE));
        assert_eq!(kind_and_error(&reply).0, MessageType::MethodReturn);
        assert_eq!(window.try_recv().unwrap(), "https://e.example/quiet");
        assert_eq!(window.try_recv().unwrap(), "https://e.example/b");
    }

    /// Only an `http` or `https` link without whitespace or controls,
    /// within the bound, is taken, as the portal admits one; another
    /// member is unknown.
    #[test]
    fn only_a_link_is_taken() {
        let (mut broker, window, _worker) = started();
        broker.open();
        let long = format!("https://e.example/{}", "a".repeat(MAX_URL_BYTES));
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://e.example/a b",
            "https://e.example/\u{7}",
            "https:e.example",
            &long,
        ] {
            let reply = broker.open_url(PORTAL_UNIQUE, url, Some(PORTAL_UNIQUE));
            assert_eq!(
                kind_and_error(&reply),
                (MessageType::Error, Some(INVALID_ARGS.to_string())),
                "{url}"
            );
        }
        let call = Builder::method_call(Endian::Little, PATH, Some(INTERFACE), "Quit")
            .sender(PORTAL_UNIQUE)
            .destination(WEB_UNIQUE);
        broker.send(call);
        assert_eq!(
            kind_and_error(&broker.frame()),
            (MessageType::Error, Some(UNKNOWN_METHOD.to_string()))
        );
        assert!(window.try_recv().is_err());
        assert!(link("HTTP://E.example/"));
        assert!(link("https://e.example/caf\u{e9}"));
    }

    /// Links past those waiting for the window are refused as busy; once
    /// the window has gone, the intake ends.
    #[test]
    fn a_full_or_closed_window_refuses() {
        let (mut broker, window, worker) = started();
        broker.open();
        for _ in 0..WAITING {
            let reply = broker.open_url(PORTAL_UNIQUE, "https://e.example/", Some(PORTAL_UNIQUE));
            assert_eq!(kind_and_error(&reply).0, MessageType::MethodReturn);
        }
        let reply = broker.open_url(PORTAL_UNIQUE, "https://e.example/", Some(PORTAL_UNIQUE));
        assert_eq!(kind_and_error(&reply).1.as_deref(), Some(LIMITS));
        drop(window);
        let reply = broker.open_url(PORTAL_UNIQUE, "https://e.example/", Some(PORTAL_UNIQUE));
        assert_eq!(kind_and_error(&reply).1.as_deref(), Some(FAILED));
        assert_eq!(worker.join().unwrap(), Ok(()));
    }

    /// Off unless the setting asks, and only with a unix-path bus.
    #[test]
    fn the_intake_is_off_unless_asked() {
        for attempts in 0..2 {
            assert!(start(
                td_alloc::Alloc::new(attempts),
                Some(OsStr::new(FROM_PORTAL)),
                Some("unix:path=/nonexistent/bus")
            )
            .is_none());
        }
        assert!(start(
            td_alloc::Alloc::UNLIMITED,
            None,
            Some("unix:path=/nonexistent/bus")
        )
        .is_none());
        assert!(start(
            td_alloc::Alloc::UNLIMITED,
            Some(OsStr::new("yes")),
            Some("unix:path=/nonexistent/bus")
        )
        .is_none());
        assert!(start(
            td_alloc::Alloc::UNLIMITED,
            Some(OsStr::new(FROM_PORTAL)),
            Some("tcp:host=e.example")
        )
        .is_none());
        assert!(start(
            td_alloc::Alloc::UNLIMITED,
            Some(OsStr::new(FROM_PORTAL)),
            None
        )
        .is_none());
    }
}
