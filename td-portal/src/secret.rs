//! td.Secret1 returns credential bytes, not the upstream Secret master key.

use super::*;
use crate::notebook_wire::{self, put_binding, Bytes, MailBinding, Reader, Wire};
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

const LIMIT: usize = 16;
const PER_OWNER: usize = 4;
pub(super) struct Receipt {
    pub owner: String,
    app: String,
    name: String,
    deadline: Instant,
}

const DENIED: &str = "org.freedesktop.portal.Error.NotAllowed";

pub(super) struct Pending {
    pub owner: String,
    name: String,
    binding: Option<MailBinding>,
    serial: u32,
    endian: Endian,
    deadline: Instant,
}

pub(super) fn is_call(call: &Message<'_>) -> bool {
    call.kind == MessageType::MethodCall
        && call.fields.path == Some(PORTAL_PATH)
        && call.fields.interface == Some(SECRET_INTERFACE)
        && matches!(call.fields.member, Some("Retrieve" | "RetrieveMail"))
}

fn error(connection: &mut Connection, pending: &Pending, name: &str, text: &str) -> io::Result<()> {
    let serial = connection.next_serial()?;
    connection.write_frame(&method_error(
        pending.endian,
        serial,
        pending.serial,
        &pending.owner,
        name,
        text,
    )?)
}

pub(super) fn begin(
    connection: &mut Connection,
    state: &mut ServiceState,
    call: &Message<'_>,
) -> io::Result<()> {
    if call.flags & message::FLAG_NO_REPLY_EXPECTED != 0 {
        return Ok(());
    }
    let owner = call
        .fields
        .sender
        .ok_or_else(|| io::Error::other("Retrieve has no broker sender"))?;
    let (name, binding) = match (call.fields.member, call.args()) {
        (Some("Retrieve"), [Value::Str(name)])
            if exact_signature(call, "s") && secret_store::valid_name(name) =>
        {
            (Some((*name).to_owned()), None)
        }
        (Some("RetrieveMail"), [Value::Str(account), Value::Str(server), Value::Str(username)])
            if exact_signature(call, "sss") =>
        {
            match MailBinding::new(
                (*account).to_owned(),
                (*server).to_owned(),
                (*username).to_owned(),
            ) {
                Ok(binding) => (Some((*account).to_owned()), Some(binding)),
                Err(_) => (None, None),
            }
        }
        _ => (None, None),
    };
    let pending = Pending {
        owner: owner.into(),
        name: name.clone().unwrap_or_default(),
        binding,
        serial: call.serial,
        endian: call.endian,
        deadline: Instant::now() + EXCHANGE_TIMEOUT,
    };
    if name.is_none() {
        return error(
            connection,
            &pending,
            "org.freedesktop.DBus.Error.InvalidArgs",
            "Retrieve takes a credential name; RetrieveMail takes account, server and username",
        );
    }
    if state.secrets.len() + state.secret_receipts.len() + state.notebook_secrets.len() >= LIMIT
        || state.secrets.values().filter(|p| p.owner == owner).count()
            + state
                .secret_receipts
                .values()
                .filter(|p| p.owner == owner)
                .count()
            + state
                .notebook_secrets
                .iter()
                .filter(|p| p.pending.owner == owner)
                .count()
            >= PER_OWNER
    {
        return error(
            connection,
            &pending,
            "org.freedesktop.DBus.Error.LimitsExceeded",
            "too many credential requests",
        );
    }
    let serial = connection.next_serial()?;
    let query = credentials_query(serial, owner)?;
    state.secrets.insert(serial, pending);
    connection.write_frame(&query)
}

pub(super) fn identity_reply(
    connection: &mut Connection,
    state: &mut ServiceState,
    reply: &Message<'_>,
) -> io::Result<bool> {
    let Some(serial) = reply.fields.reply_serial else {
        return Ok(false);
    };
    if !state.secrets.contains_key(&serial) {
        return Ok(false);
    }
    if !matches!(reply.kind, MessageType::MethodReturn | MessageType::Error)
        || reply.fields.sender != Some(BUS_NAME)
        || reply.fields.destination != connection.unique.as_deref()
    {
        return Ok(true);
    }
    let pending = state
        .secrets
        .remove(&serial)
        .ok_or_else(|| io::Error::other("credential request disappeared"))?;
    let app = credentials_app_id(reply, state.application_policy.as_ref())
        .ok()
        .flatten()
        .filter(|app| secret_store::valid_name(app));
    let Some(app) = app.filter(|_| Instant::now() < pending.deadline) else {
        error(
            connection,
            &pending,
            DENIED,
            "credential caller is not an authenticated application",
        )?;
        return Ok(true);
    };
    if let Some(binding) = pending.binding.clone() {
        if app != "mail" {
            error(
                connection,
                &pending,
                DENIED,
                "only the authenticated mail application may request notebook credentials",
            )?;
            return Ok(true);
        }
        let (send, receive) = std::sync::mpsc::channel();
        if std::thread::Builder::new()
            .name("notebook-mail".into())
            .spawn(move || {
                let result = notebook_credential(&binding);
                let _ = send.send(result);
            })
            .is_err()
        {
            error(
                connection,
                &pending,
                "org.freedesktop.portal.Error.Failed",
                "notebook credential worker is unavailable",
            )?;
            return Ok(true);
        }
        state.notebook_secrets.push(NotebookPending {
            pending,
            app,
            receive,
            abandoned: false,
        });
        return Ok(true);
    }
    let result = secret_store::Store::open_owned(
        &secret_store::user_path(UI_UID),
        UI_UID,
        PORTAL_UID,
        false,
    )
    .and_then(|store| store.application_secret(&app, &pending.name))
    .and_then(|secret| secret.ok_or_else(|| "credential is not provisioned".into()));
    let secret = match result {
        Ok(secret) => secret,
        Err(_) => {
            error(
                connection,
                &pending,
                "org.freedesktop.portal.Error.Failed",
                "credential is unavailable; enroll or unlock through secure attention",
            )?;
            if app == "mail" && pending.name == "main" {
                eprintln!("TD-SECRET-LOCKED app=mail name=main");
            }
            return Ok(true);
        }
    };
    deliver(connection, state, pending, app, Bytes(secret))?;
    Ok(true)
}

fn deliver(
    connection: &mut Connection,
    state: &mut ServiceState,
    pending: Pending,
    app: String,
    secret: Bytes,
) -> io::Result<()> {
    let file = credential_file(&secret.0);
    let (file, token) = match file {
        Ok(file) => file,
        Err(_) => {
            error(
                connection,
                &pending,
                "org.freedesktop.portal.Error.Failed",
                "credential descriptor is unavailable",
            )?;
            return Ok(());
        }
    };
    state.secret_receipts.insert(
        token.clone(),
        Receipt {
            owner: pending.owner.clone(),
            app,
            name: pending.name.clone(),
            deadline: Instant::now() + EXCHANGE_TIMEOUT,
        },
    );
    let serial = connection.next_serial()?;
    let frame = message::Builder::method_return(pending.endian, pending.serial)
        .destination(&pending.owner)
        .unix_fds(1)
        .body("hs", |writer| {
            writer.uint32(0);
            writer.string(&token)
        })
        .map_err(wire_error)?
        .serial(serial)
        .encode()
        .map_err(message_error)?;
    connection
        .stream
        .set_write_timeout(Some(EXCHANGE_TIMEOUT))?;
    let sent = sys::send_with_fd(&connection.stream, &frame, file.as_raw_fd());
    connection.stream.set_write_timeout(None)?;
    sent?;
    Ok(())
}

fn credential_file(secret: &[u8]) -> io::Result<(File, String)> {
    let mut nonce = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    let name = nonce.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let path = PathBuf::from(FILE_CHOOSER_RUNTIME).join(format!(".td-secret-{name}"));
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    fs::remove_file(&path)?;
    // No pathname contains credential bytes, and the recipient gets read-only access.
    file.write_all(secret)?;
    File::open(format!("/proc/self/fd/{}", file.as_raw_fd())).map(|file| (file, name))
}

pub(super) fn expire(connection: &mut Connection, state: &mut ServiceState) -> io::Result<()> {
    let workers = std::mem::take(&mut state.notebook_secrets);
    for worker in workers {
        match worker.receive.try_recv() {
            Ok(result) if !worker.abandoned => match result {
                Ok(secret) => deliver(connection, state, worker.pending, worker.app, secret)?,
                Err(reason) => {
                    error(
                        connection,
                        &worker.pending,
                        "org.freedesktop.portal.Error.Failed",
                        &reason,
                    )?;
                    if worker.app == "mail" && worker.pending.name == "main" {
                        eprintln!("TD-NOTEBOOK-WITHHELD app=mail name=main");
                    }
                }
            },
            Ok(_) => {}
            Err(std::sync::mpsc::TryRecvError::Empty) => state.notebook_secrets.push(worker),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                if !worker.abandoned {
                    error(
                        connection,
                        &worker.pending,
                        "org.freedesktop.portal.Error.Failed",
                        "notebook worker ended",
                    )?;
                }
            }
        }
    }
    let now = Instant::now();
    state
        .secret_receipts
        .retain(|_, receipt| now < receipt.deadline);
    let expired = state
        .secrets
        .iter()
        .filter_map(|(serial, p)| (now >= p.deadline).then_some(*serial))
        .collect::<Vec<_>>();
    for serial in expired {
        if let Some(pending) = state.secrets.remove(&serial) {
            error(
                connection,
                &pending,
                DENIED,
                "credential identity lookup expired",
            )?;
        }
    }
    Ok(())
}

pub(super) fn acknowledge(
    connection: &mut Connection,
    state: &mut ServiceState,
    call: &Message<'_>,
) -> io::Result<bool> {
    if call.kind != MessageType::MethodCall
        || call.fields.path != Some(PORTAL_PATH)
        || call.fields.interface != Some(SECRET_INTERFACE)
        || call.fields.member != Some("Received")
    {
        return Ok(false);
    }
    let owner = call
        .fields
        .sender
        .ok_or_else(|| io::Error::other("credential receipt has no broker sender"))?;
    let token = match call.args() {
        [Value::Str(token)] if exact_signature(call, "s") && token.len() == 32 => Some(*token),
        _ => None,
    };
    let valid = token
        .and_then(|token| state.secret_receipts.get(token))
        .is_some_and(|receipt| receipt.owner == owner && Instant::now() < receipt.deadline);
    let serial = connection.next_serial()?;
    if !valid {
        if call.flags & message::FLAG_NO_REPLY_EXPECTED == 0 {
            connection.write_frame(&method_error(
                call.endian,
                serial,
                call.serial,
                owner,
                DENIED,
                "invalid credential receipt",
            )?)?;
        }
        return Ok(true);
    }
    let receipt = token
        .and_then(|token| state.secret_receipts.remove(token))
        .ok_or_else(|| io::Error::other("credential receipt disappeared"))?;
    if call.flags & message::FLAG_NO_REPLY_EXPECTED == 0 {
        connection.write_frame(&method_return(
            call.endian,
            serial,
            call.serial,
            owner,
            "",
            |_| Ok(()),
        )?)?;
    }
    if receipt.app == "mail" && receipt.name == "main" {
        eprintln!("TD-SECRET-READY app=mail name=main");
    }
    Ok(true)
}

pub(super) struct DescriptorReader {
    stream: UnixStream,
    count: u32,
    /// The descriptors received with the frame being read, adopted at
    /// receipt so each has one owner until the frame's consumer drops it.
    files: Vec<File>,
}
impl DescriptorReader {
    pub fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            count: 0,
            files: Vec::new(),
        }
    }
    pub fn finish(&mut self, frame: IncomingFrame) -> io::Result<IncomingFrame> {
        let count = std::mem::take(&mut self.count);
        let mut files = std::mem::take(&mut self.files);
        // Only OpenFile's one descriptor is ever used; any other freight is
        // closed here, so queued frames cannot hold the portal's descriptors.
        if count != 1 {
            files.clear();
        }
        match frame {
            IncomingFrame::Message(bytes) if count != 0 => Ok(IncomingFrame::Descriptors {
                bytes,
                count,
                files,
            }),
            frame => Ok(frame),
        }
    }
}
impl Read for DescriptorReader {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let received =
            sys::recv_with_fds(&self.stream, bytes).map_err(|e| io::Error::other(e.to_string()))?;
        let count = received.fds.len() as u32;
        let mut fds = received.fds.into_iter();
        while let Some(fd) = fds.next() {
            // Each number leaves the received list before its adoption.
            match sys::take_received(fd) {
                Ok(file) => self.files.push(file),
                Err(why) => {
                    sys::discard_received(&fds.collect::<Vec<_>>());
                    return Err(io::Error::other(why));
                }
            }
        }
        self.count = self.count.saturating_add(count);
        if self.count > message::MAX_FDS_PER_MESSAGE {
            return Err(io::Error::other("too many incoming portal descriptors"));
        }
        Ok(received.count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame keeps the files that arrived with its first bytes only when
    /// there is exactly one, OpenFile's shape; other freight closes at once.
    #[test]
    fn the_reader_keeps_one_received_file_and_closes_other_freight() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        let mut reader = DescriptorReader::new(receiver);
        let file = File::open("/proc/self/exe").unwrap();
        sys::send_with_fd(&sender, b"one", std::os::fd::AsRawFd::as_raw_fd(&file)).unwrap();
        let mut bytes = [0u8; 3];
        reader.read_exact(&mut bytes).unwrap();
        let IncomingFrame::Descriptors { count, files, .. } = reader
            .finish(IncomingFrame::Message(bytes.to_vec()))
            .unwrap()
        else {
            panic!("a descriptor frame");
        };
        assert_eq!((count, files.len()), (1, 1));
        for _ in 0..2 {
            sys::send_with_fd(&sender, b"x", std::os::fd::AsRawFd::as_raw_fd(&file)).unwrap();
        }
        let mut bytes = [0u8; 2];
        reader.read_exact(&mut bytes).unwrap();
        let IncomingFrame::Descriptors { count, files, .. } = reader
            .finish(IncomingFrame::Message(bytes.to_vec()))
            .unwrap()
        else {
            panic!("a descriptor frame");
        };
        assert_eq!((count, files.len()), (2, 0));
    }

    #[test]
    fn notebook_requests_validate_tuple_before_querying_identity() {
        let (mut connection, mut peer) = connection();
        let mut state = super::super::tests::service_state();
        for (server, valid) in [
            ("https://mail.invalid/jmap", true),
            ("", false),
            ("https://mail.invalid/\n", false),
        ] {
            let bytes = message::Builder::method_call(
                Endian::Little,
                PORTAL_PATH,
                Some(SECRET_INTERFACE),
                "RetrieveMail",
            )
            .serial(1)
            .sender(":1.9")
            .destination(PORTAL_NAME)
            .body("sss", |w| {
                w.string("work")?;
                w.string(server)?;
                w.string("me")
            })
            .unwrap()
            .encode()
            .unwrap();
            let (call, _) = message::decode(&bytes, 0).unwrap();
            begin(&mut connection, &mut state, &call).unwrap();
            let IncomingFrame::Message(frame) = read_frame(&mut peer).unwrap() else {
                panic!("frame")
            };
            let (frame, _) = message::decode(&frame, 0).unwrap();
            if valid {
                assert_eq!(frame.fields.member, Some("GetConnectionCredentials"));
                let pending = state.secrets.remove(&frame.serial).unwrap();
                let binding = pending.binding.unwrap();
                assert_eq!(binding.account(), "work");
                assert_eq!(binding.server(), server);
                assert_eq!(binding.username(), "me");
            } else {
                assert_eq!(
                    frame.fields.error_name,
                    Some("org.freedesktop.DBus.Error.InvalidArgs")
                );
            }
            assert!(state.notebook_secrets.is_empty());
            assert!(state.secrets.is_empty());
        }
    }

    fn connection() -> (Connection, UnixStream) {
        let (stream, peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        (
            Connection {
                stream,
                serial: 10,
                unique: Some(":1.10".into()),
                until: None,
                setup_events: Vec::new(),
            },
            peer,
        )
    }

    fn retrieve() -> Vec<u8> {
        message::Builder::method_call(
            Endian::Little,
            PORTAL_PATH,
            Some(SECRET_INTERFACE),
            "Retrieve",
        )
        .serial(1)
        .sender(":1.9")
        .destination(PORTAL_NAME)
        .body("s", |w| w.string("main"))
        .unwrap()
        .encode()
        .unwrap()
    }

    #[test]
    fn identities_are_broker_only_and_unconfined_is_refused() {
        let (mut connection, mut peer) = connection();
        let mut state = super::super::tests::service_state();
        let bytes = retrieve();
        let (call, _) = message::decode(&bytes, 0).unwrap();
        begin(&mut connection, &mut state, &call).unwrap();
        let IncomingFrame::Message(query) = read_frame(&mut peer).unwrap() else {
            panic!("query");
        };
        let (query, _) = message::decode(&query, 0).unwrap();
        assert_eq!(query.fields.destination, Some(BUS_NAME));
        assert_eq!(query.fields.member, Some("GetConnectionCredentials"));
        assert_eq!(query.args(), &[Value::Str(":1.9")]);
        for sender in [":1.99", BUS_NAME] {
            let bytes = message::Builder::method_return(Endian::Little, query.serial)
                .serial(50)
                .sender(sender)
                .destination(":1.10")
                .body("a{sv}", |w| {
                    w.array("{sv}", |w| {
                        w.dict_entry(|w| {
                            w.string("UnixUserID")?;
                            w.variant("u", |w| {
                                w.uint32(UI_UID);
                                Ok(())
                            })
                        })
                    })
                })
                .unwrap()
                .encode()
                .unwrap();
            let (reply, _) = message::decode(&bytes, 0).unwrap();
            assert!(identity_reply(&mut connection, &mut state, &reply).unwrap());
            assert_eq!(state.secrets.len(), usize::from(sender != BUS_NAME));
        }
        let IncomingFrame::Message(refusal) = read_frame(&mut peer).unwrap() else {
            panic!("refusal");
        };
        let (refusal, _) = message::decode(&refusal, 0).unwrap();
        assert_eq!(refusal.fields.error_name, Some(DENIED));
        assert!(state.secret_receipts.is_empty());
    }

    #[test]
    fn incoming_descriptors_are_closed_and_refused_without_losing_the_next_call() {
        let (service, mut peer) = UnixStream::pair().unwrap();
        let file = File::open("/dev/null").unwrap();
        let bytes = message::Builder::method_call(
            Endian::Little,
            PORTAL_PATH,
            Some(SECRET_INTERFACE),
            "Retrieve",
        )
        .serial(1)
        .sender(":1.9")
        .destination(PORTAL_NAME)
        .unix_fds(1)
        .body("h", |w| {
            w.uint32(0);
            Ok(())
        })
        .unwrap()
        .encode()
        .unwrap();
        sys::send_with_fd(&peer, &bytes, file.as_raw_fd()).unwrap();
        peer.write_all(&retrieve()).unwrap();
        let mut reader = DescriptorReader::new(service);
        let first = read_frame(&mut reader).unwrap();
        assert!(matches!(
            reader.finish(first).unwrap(),
            IncomingFrame::Descriptors { count: 1, .. }
        ));
        let next = read_frame(&mut reader).unwrap();
        assert!(matches!(
            reader.finish(next).unwrap(),
            IncomingFrame::Message(_)
        ));
    }

    #[test]
    fn receipts_are_owner_bound_expiring_and_one_use() {
        let (mut connection, mut peer) = connection();
        let token = "01234567890123456789012345678901";
        let mut state = super::super::tests::service_state();
        state.secret_receipts.insert(
            token.into(),
            Receipt {
                owner: ":1.9".into(),
                app: "other".into(),
                name: "main".into(),
                deadline: Instant::now() + EXCHANGE_TIMEOUT,
            },
        );
        for (owner, accepted) in [(":1.99", false), (":1.9", true), (":1.9", false)] {
            let bytes = message::Builder::method_call(
                Endian::Little,
                PORTAL_PATH,
                Some(SECRET_INTERFACE),
                "Received",
            )
            .serial(1)
            .sender(owner)
            .destination(PORTAL_NAME)
            .body("s", |w| w.string(token))
            .unwrap()
            .encode()
            .unwrap();
            let (call, _) = message::decode(&bytes, 0).unwrap();
            assert!(acknowledge(&mut connection, &mut state, &call).unwrap());
            let IncomingFrame::Message(reply) = read_frame(&mut peer).unwrap() else {
                panic!("reply");
            };
            let (reply, _) = message::decode(&reply, 0).unwrap();
            assert_eq!(reply.kind == MessageType::MethodReturn, accepted);
        }
    }

    #[test]
    fn extra_descriptor_call_sites_are_confined() {
        let source = include_str!("secret.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        // The bus reader adopts what it receives, so OpenFile's descriptor
        // has one owner; a failed adoption disposes of the numbers left.
        for site in [
            "sys::send_with_fd(",
            "sys::recv_with_fds(",
            "sys::take_received(",
            "sys::discard_received(",
        ] {
            assert_eq!(source.matches(site).count(), 1);
        }
        for (name, other) in [
            ("main.rs", include_str!("main.rs")),
            ("open_uri.rs", include_str!("open_uri.rs")),
            ("handoff.rs", include_str!("handoff.rs")),
        ] {
            let other = other.split("#[cfg(test)]").next().unwrap();
            assert!(!other.contains("sys::take_received("), "{name}");
            assert!(!other.contains("from_raw_fd"), "{name}");
            if name != "main.rs" {
                assert!(!other.contains("sys::send_with_fd("), "{name}");
            }
        }
        // The FileChooser's one send, a chosen file's descriptor to td-web,
        // one a message (applications/portals.md, "Caller authentication");
        // main.rs's tests send none.
        let main = include_str!("main.rs");
        assert_eq!(main.matches("sys::send_with_fd(").count(), 1);
        assert!(main.contains("let sent = sys::send_with_fd(&connection.stream, &frame, fd);"));
    }
    #[test]
    fn names_cannot_select_another_application() {
        for name in ["", "mail/main", "../main", "main.other", "main\0", "main\n"] {
            assert!(!secret_store::valid_name(name));
        }
        assert!(secret_store::valid_name("main"));
    }
}

pub(super) struct NotebookPending {
    pending: Pending,
    app: String,
    receive: std::sync::mpsc::Receiver<Result<Bytes, String>>,
    abandoned: bool,
}

pub(super) fn depart(state: &mut ServiceState, owner: &str) {
    for worker in &mut state.notebook_secrets {
        if worker.pending.owner == owner {
            worker.abandoned = true;
        }
    }
}

fn notebook_credential(binding: &MailBinding) -> Result<Bytes, String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let end = Instant::now() + Duration::from_secs(5);
    for path in ["/run", "/run/td-authd", "/run/td-authd/1000"] {
        let metadata =
            fs::symlink_metadata(path).map_err(|_| "trusted notebook endpoint is unavailable")?;
        if !metadata.is_dir()
            || metadata.uid() != 0
            || metadata.gid() != 0
            || metadata.mode() & 0o7022 != 0
        {
            return Err("trusted notebook endpoint has an invalid parent".into());
        }
    }
    let metadata = fs::symlink_metadata(notebook_wire::MAIL_SOCKET)
        .map_err(|_| "open td-pass from the launcher first")?;
    if !metadata.file_type().is_socket()
        || metadata.uid() != PORTAL_UID
        || metadata.gid() != PORTAL_UID
        || metadata.mode() & 0o7777 != 0o600
    {
        return Err("trusted notebook endpoint has invalid ownership".into());
    }
    let stream = bus_client::connect_within(
        Path::new(notebook_wire::MAIL_SOCKET),
        Duration::from_secs(2),
        "notebook-connect",
    )
    .map_err(|_| "trusted notebook is unavailable")?;
    let mut wire = Wire::new(stream)?;
    wire.bound(end);
    let mut request = Bytes(vec![1]);
    put_binding(&mut request, binding)?;
    wire.send(&request.0)?;
    let response = wire.receive_bounded(Duration::from_secs(5), notebook_wire::MAIL_LIMIT)?;
    let mut input = Reader::new(&response.0);
    match input.byte()? {
        0 => {
            let secret = input.field(4096)?;
            if secret.is_empty() {
                return Err("notebook credential is empty".into());
            }
            let secret = Bytes(secret.to_vec());
            input.finish()?;
            Ok(secret)
        }
        1 => {
            let reason = input.text(4096)?.to_owned();
            input.finish()?;
            Err(reason)
        }
        _ => Err("invalid trusted notebook response".into()),
    }
}
