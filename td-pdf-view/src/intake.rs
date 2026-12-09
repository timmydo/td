//! Documents the desktop portal hands td-pdf-view (td-pdf/DESIGN.md §8.5,
//! "Open with"): with `PDF_DOCUMENTS_FROM` set to `portal`, as td's `pdf`
//! application will set it, td-pdf-view holds a name under its
//! `org.td.pdf.*` grant on the session bus and takes `Open(ss)` at
//! `/org/td/pdf` from the desktop portal alone, through the portal intake
//! td-busd's source keeps (`portal_intake.rs`). A call names a copy the
//! portal made in td-pdf-view's own handoff directory: the subdirectory
//! the portal made for it and the file's name, each held to the shape the
//! portal gives it, so `main.rs` opens the copy there and nowhere else.

use crate::message::Message;
use crate::portal_intake::{self, Refusal, Serves, Spec, INVALID_ARGS, UNKNOWN_METHOD};
use crate::wire::Value;
use std::ffi::OsStr;
use std::sync::mpsc::Receiver;

/// The setting that turns the intake on, and its one value.
pub const SETTING: &str = "PDF_DOCUMENTS_FROM";
const FROM_PORTAL: &str = "portal";
/// Where the portal finds td-pdf-view: names under the grant's base, the
/// object and the method.
pub const NAME_BASE: &str = "org.td.pdf";
pub const PATH: &str = "/org/td/pdf";
pub const INTERFACE: &str = "org.td.pdf";
pub const MEMBER: &str = "Open";
/// The portal's bounds on a copy's name (td-portal/src/handoff.rs), and on
/// each hexadecimal half of its subdirectory's: a 128-bit time stamp and a
/// 64-bit sequence.
const MAX_NAME_BYTES: usize = 128;
const MAX_STAMP_DIGITS: usize = 32;
const MAX_SEQUENCE_DIGITS: usize = 16;

/// A document the portal handed td-pdf-view: its copy's subdirectory and
/// name in the handoff directory.
#[derive(Debug, Eq, PartialEq)]
pub struct Handed {
    pub directory: String,
    pub name: String,
}

static SPEC: Spec = Spec {
    program: "td-pdf-view",
    intake: "documents",
    thread: "td-pdf-view-documents",
    connect: "td-pdf-view-documents-connect",
    name_base: NAME_BASE,
    not_portal: "td-pdf-view takes documents from the desktop portal alone",
    portal_unknown: "td-pdf-view could not ask the bus who the portal is: ask again",
    busy: "td-pdf-view is busy: ask again",
    full: "td-pdf-view has documents waiting: ask again",
    closed: "td-pdf-view's window has closed",
};

static SERVES: Serves<Handed> = Serves {
    check: asked,
    take: taken,
};

/// Starts taking documents when `setting` asks for it and `address` names
/// a unix-path bus: the window's end of the documents handed, else none.
pub fn start(
    admission: td_alloc::Alloc,
    setting: Option<&OsStr>,
    address: Option<&str>,
) -> Option<Receiver<Handed>> {
    if !asked_for(setting) {
        return None;
    }
    portal_intake::start(admission, address, &SPEC, &SERVES)
}

/// Whether `setting` turns the intake on: `portal`, and nothing else.
pub fn asked_for(setting: Option<&OsStr>) -> bool {
    setting == Some(OsStr::new(FROM_PORTAL))
}

/// What a call to td-pdf-view asks: `Open` with a subdirectory and a name
/// the portal could have made; any other member is unknown.
fn asked(call: &Message<'_>) -> Result<(), Refusal> {
    let fields = &call.fields;
    if fields.path != Some(PATH)
        || fields.interface != Some(INTERFACE)
        || fields.member != Some(MEMBER)
    {
        return Err((UNKNOWN_METHOD, "td-pdf-view serves Open alone"));
    }
    match (fields.signature, call.args()) {
        (Some("ss"), [Value::Str(directory), Value::Str(name)])
            if directory_name(directory) && file_name(name) =>
        {
            Ok(())
        }
        _ => Err((
            INVALID_ARGS,
            "Open takes a handoff subdirectory and a file name",
        )),
    }
}

/// The document of a call `asked` admitted, for the window.
fn taken(admission: &td_alloc::Alloc, call: &Message<'_>) -> Result<Handed, portal_intake::Error> {
    let [Value::Str(directory), Value::Str(name)] = call.args() else {
        return Err("an admitted call lost its document");
    };
    let memory = |_| "no memory for a document's name";
    Ok(Handed {
        directory: td_alloc::string_in(admission, directory).map_err(memory)?,
        name: td_alloc::string_in(admission, name).map_err(memory)?,
    })
}

/// Whether `directory` is a subdirectory's name as the portal makes one:
/// lowercase hexadecimal, a dash, lowercase hexadecimal.
pub fn directory_name(directory: &str) -> bool {
    let hex = |part: &str, most: usize| {
        (1..=most).contains(&part.len())
            && part
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    };
    directory.split_once('-').is_some_and(|(stamp, sequence)| {
        hex(stamp, MAX_STAMP_DIGITS) && hex(sequence, MAX_SEQUENCE_DIGITS)
    })
}

/// Whether `name` is a copy's name as the portal makes one: its alphabet,
/// one to `MAX_NAME_BYTES` bytes, and no leading dot, so never a
/// directory's own name.
pub fn file_name(name: &str) -> bool {
    (1..=MAX_NAME_BYTES).contains(&name.len())
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{self, Builder, MessageType};
    use crate::portal_intake::Error;
    use crate::wire::Endian;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;
    use std::thread;

    const BUS: &str = "org.freedesktop.DBus";
    const PORTAL: &str = "org.freedesktop.portal.Desktop";
    const PORTAL_UNIQUE: &str = ":1.5";
    const VIEW_UNIQUE: &str = ":1.9";
    const PRIMARY_OWNER: u32 = 1;

    #[test]
    fn a_document_is_named_as_the_portal_names_its_copies() {
        assert!(directory_name("18c1f2a3b4c5d6e7-1"));
        assert!(directory_name(&format!(
            "{}-{}",
            "f".repeat(32),
            "f".repeat(16)
        )));
        for refused in [
            "",
            "-",
            "1-",
            "-1",
            "1-2-3",
            "1_2",
            "A-1",
            "../1-2",
            "1-2/..",
            &format!("{}-1", "f".repeat(33)),
        ] {
            assert!(!directory_name(refused), "{refused:?}");
        }
        assert!(file_name("Report-2026_v1.0+final.pdf"));
        for refused in ["", ".", "..", ".a.pdf", "a/b.pdf", "a b.pdf", "\u{e9}.pdf"] {
            assert!(!file_name(refused), "{refused:?}");
        }
        assert!(file_name(&"a".repeat(MAX_NAME_BYTES)));
        assert!(!file_name(&"a".repeat(MAX_NAME_BYTES + 1)));
    }

    fn call(directory: &str, name: &str, member: &str) -> Vec<u8> {
        Builder::method_call(Endian::Little, PATH, Some(INTERFACE), member)
            .sender(PORTAL_UNIQUE)
            .destination(VIEW_UNIQUE)
            .serial(7)
            .body("ss", |writer| {
                writer.string(directory)?;
                writer.string(name)
            })
            .unwrap()
            .encode()
            .unwrap()
    }

    #[test]
    fn only_open_with_a_handoff_copy_is_admitted() {
        let checked = |frame: Vec<u8>| {
            let (call, _) = message::decode(&frame, 0).unwrap();
            asked(&call).map_err(|(error, _)| error)
        };
        assert_eq!(checked(call("18c-1", "a.pdf", MEMBER)), Ok(()));
        assert_eq!(
            checked(call("18c-1", "a.pdf", "Close")),
            Err(UNKNOWN_METHOD)
        );
        assert_eq!(checked(call("..", "a.pdf", MEMBER)), Err(INVALID_ARGS));
        assert_eq!(
            checked(call("18c-1", "../a.pdf", MEMBER)),
            Err(INVALID_ARGS)
        );
        let frame = call("18c-1", "a.pdf", MEMBER);
        let (admitted, _) = message::decode(&frame, 0).unwrap();
        let admission = td_alloc::Alloc::UNLIMITED;
        let handed = taken(&admission, &admitted).unwrap();
        assert_eq!(
            handed,
            Handed {
                directory: "18c-1".into(),
                name: "a.pdf".into()
            }
        );
    }

    /// The broker's end, enough to bring the intake up and hand it a call.
    struct Broker {
        stream: UnixStream,
        serial: u32,
    }

    impl Broker {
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

        fn reply(&mut self, frame: &[u8], body: (&str, u32, Option<&str>)) {
            let (call, _) = message::decode(frame, 0).unwrap();
            let reply = Builder::method_return(Endian::Little, call.serial)
                .sender(BUS)
                .destination(VIEW_UNIQUE);
            let reply = match body {
                ("s", _, Some(text)) => reply.body("s", |writer| writer.string(text)).unwrap(),
                (_, code, _) => reply
                    .body("u", |writer| {
                        writer.uint32(code);
                        Ok(())
                    })
                    .unwrap(),
            };
            self.send(reply);
        }
    }

    /// The portal's `Open` reaches the window, under td-pdf-view's name.
    #[test]
    fn the_portals_document_reaches_the_window() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (documents, window) = mpsc::sync_channel(portal_intake::WAITING);
        let worker = thread::spawn(move || -> Result<(), Error> {
            portal_intake::run(
                td_alloc::Alloc::UNLIMITED,
                theirs,
                1000,
                42,
                &SPEC,
                &SERVES,
                &documents,
            )
        });
        let mut broker = Broker {
            stream: ours,
            serial: 0,
        };
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while byte[0] != b'\n' {
            broker.stream.read_exact(&mut byte).unwrap();
            line.push(byte[0]);
        }
        broker
            .stream
            .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
            .unwrap();
        let mut begin = [0u8; 7];
        broker.stream.read_exact(&mut begin).unwrap();
        let hello = broker.frame();
        broker.reply(&hello, ("s", 0, Some(VIEW_UNIQUE)));
        let name = broker.frame();
        let (request, _) = message::decode(&name, 0).unwrap();
        assert_eq!(request.args()[0].as_str(), Some("org.td.pdf.p42"));
        broker.reply(&name, ("u", PRIMARY_OWNER, None));
        broker
            .stream
            .write_all(&call("18c-1", "a.pdf", MEMBER))
            .unwrap();
        let owner = broker.frame();
        let (asked, _) = message::decode(&owner, 0).unwrap();
        assert_eq!(asked.args()[0].as_str(), Some(PORTAL));
        broker.reply(&owner, ("s", 0, Some(PORTAL_UNIQUE)));
        let answered = broker.frame();
        let (answered, _) = message::decode(&answered, 0).unwrap();
        assert_eq!(answered.kind, MessageType::MethodReturn);
        assert_eq!(window.recv().unwrap().name, "a.pdf");
        drop(window);
        drop(broker);
        assert!(worker.join().unwrap().is_err());
    }
}
