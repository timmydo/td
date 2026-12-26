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

//! td-portal — the supervised desktop portal service.
//!
//! The service owns the synchronous Settings interface and the bounded shared
//! portal handle core. A root supervisor obtains td-busd's one-shot ownership
//! capability, starts its direct unprivileged child through `td-login
//! exec-service-as`, and stays alive while that child owns
//! `org.freedesktop.portal.Desktop`.

#[path = "../../td-busd/src/app_policy.rs"]
#[allow(dead_code)]
mod app_policy;
#[path = "../../td-busd/src/bus_client.rs"]
#[allow(
    dead_code,
    reason = "the portal is handed its bus socket and parses no address"
)]
mod bus_client;
#[path = "../../td-secret/src/crypto.rs"]
mod crypto;
#[path = "../../td-fido/src/fido_cbor.rs"]
#[allow(
    dead_code,
    reason = "shared token-protected store format and trusted release"
)]
mod fido_cbor;
#[path = "../../td-fido/src/fido_ctap.rs"]
#[allow(
    dead_code,
    reason = "shared token-protected store format and trusted release"
)]
mod fido_ctap;
#[path = "../../td-fido/src/fido_enroll.rs"]
#[allow(
    dead_code,
    reason = "shared token-protected store format and trusted release"
)]
mod fido_enroll;
#[path = "../../td-fido/src/fido_hid.rs"]
#[allow(
    dead_code,
    reason = "shared token-protected store format and trusted release"
)]
mod fido_hid;
#[path = "../../td-secret/src/fido_metadata.rs"]
#[allow(
    dead_code,
    reason = "shared token-protected store format and trusted release"
)]
mod fido_metadata;
mod handles;
mod handoff;
#[path = "../../td-busd/src/message.rs"]
#[allow(
    dead_code,
    reason = "the shared broker codec is broader than one portal"
)]
mod message;
#[path = "../../td-busd/src/name.rs"]
mod name;
#[path = "../../td-secret/src/notebook_wire.rs"]
#[allow(dead_code, reason = "shared bounded notebook mail codec")]
mod notebook_wire;
mod open_uri;
mod secret;
#[path = "../../td-secret/src/store.rs"]
#[allow(dead_code, reason = "firstboot and the console share the store writer")]
mod secret_store;
mod settings;
#[path = "../../td-secret/src/sys.rs"]
#[allow(
    dead_code,
    reason = "the shared syscall surface is broader than the secret store's use"
)]
mod sys;
// td-fs's fixture guard, for tests that own a directory.
#[cfg(test)]
#[path = "../../td-fs/src/temp_dir.rs"]
mod temp_dir;
// The name td-secret's `#[path]` store tests use for that guard.
#[cfg(test)]
use temp_dir as test_temp;
#[path = "../../td-secret/src/tpm.rs"]
#[allow(
    dead_code,
    reason = "shared sealed-store format and root enrollment entry points"
)]
mod tpm;
#[path = "../../td-busd/src/wire.rs"]
#[allow(
    dead_code,
    reason = "the shared broker codec is broader than one portal"
)]
mod wire;
// The workload account ledger the application policy resolves uids from.
#[path = "../../engine/src/workload_accounts.rs"]
#[allow(
    dead_code,
    reason = "the portal reads the ledger; td-firstboot seeds it"
)]
mod workload_accounts;

// The file chooser and its private-Wayland dialog live in the crate library
// (`lib.rs`), shared with the integration tests; the binary drives them.
use td_portal::{chooser, dialog, file_chooser};

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use handles::{HandleKind, Handles, LookupError, ReserveError};
use message::{Message, MessageType};
use settings::{Settings, APPEARANCE, GNOME_INTERFACE, NAMESPACE_COUNT};
use wire::{Endian, Limits, Value, WireError, Writer};

const BUS_NAME: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const PORTAL_ACTIVATION_INTERFACE: &str = "td.Portal1";
const PORTAL_ACTIVATION_PATH: &str = "/td/Portal1";
const PORTAL_NAME: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SETTINGS_INTERFACE: &str = "org.freedesktop.portal.Settings";
const BACKGROUND_INTERFACE: &str = "org.freedesktop.portal.Background";
const SECRET_INTERFACE: &str = "td.Secret1";
const FILE_CHOOSER_INTERFACE: &str = "org.freedesktop.portal.FileChooser";
const UNAVAILABLE_INTERFACES: [(&str, &str); 5] = [
    ("org.freedesktop.portal.ScreenCast", "CreateSession"),
    ("org.freedesktop.portal.RemoteDesktop", "CreateSession"),
    ("org.freedesktop.portal.Camera", "AccessCamera"),
    ("org.freedesktop.portal.Secret", "RetrieveSecret"),
    ("org.freedesktop.portal.Print", "Print"),
];
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
const INTROSPECT_INTERFACE: &str = "org.freedesktop.DBus.Introspectable";
const PEER_INTERFACE: &str = "org.freedesktop.DBus.Peer";
const UNKNOWN_INTERFACE_ERROR: &str = "org.freedesktop.DBus.Error.UnknownInterface";
const UNKNOWN_INTERFACE_TEXT: &str = "that portal interface is not published";
const UNKNOWN_METHOD_ERROR: &str = "org.freedesktop.DBus.Error.UnknownMethod";
const UNKNOWN_METHOD_TEXT: &str = "td-portal does not serve that method";
const SETTINGS_VERSION: u32 = 1;
const BACKGROUND_VERSION: u32 = 1;
const FILE_CHOOSER_VERSION: u32 = 3;
const SESSION_VERSION: u32 = 1;
const REQUEST_NAME_DO_NOT_QUEUE: u32 = 4;
const REQUEST_NAME_PRIMARY_OWNER: u32 = 1;
const UI_UID: u32 = 1000;
const PORTAL_LOGIN: &str = "/bin/td-login";
const PORTAL_PROGRAM: &str = "/bin/td-portal";
const PORTAL_UID: u32 = 991;
const PORTAL_USER: &str = "tdp1000";
const ACTIVATION_TOKEN_BYTES: usize = 32;
const MAX_PORTAL_FRAME: usize = 256 * 1024;
const MAX_UNRELATED_MESSAGES: usize = 16;
const MAX_NAMESPACE_FILTERS: usize = 32;
const MAX_NAMESPACE_BYTES: usize = 255;
const MAX_PORTAL_OPTIONS: usize = 32;
const MAX_PENDING_IDENTITIES: usize = 16;
const MAX_PENDING_IDENTITIES_PER_OWNER: usize = 4;
const MAX_PENDING_OPENS: usize = 15;
const MAX_PENDING_OPENS_PER_OWNER: usize = 3;
const MAX_ACTIVE_FILE_CHOOSERS: usize = 1;
/// Callers whose open-with cooldown is remembered at once.
const CHOOSER_CALLERS: usize = 8;
const MAX_QUEUED_SERVICE_EVENTS: usize = 32;
const MAX_FILE_CHOOSER_TITLE_BYTES: usize = 256;
const OWNER_AUDIT_INTERVAL: Duration = Duration::from_secs(10);
const FILE_CHOOSER_SOCKET: &str = "/run/td-compositor/1000/td-portal-wayland-0";
const FILE_CHOOSER_RUNTIME: &str = "/run/td-portal/1000";
const FIREFOX_HOST_DOWNLOADS: &str = "/var/td-portal-files/1000/Downloads";
const FIREFOX_GUEST_DOWNLOADS: &str = "/home/td/Downloads";
/// The person's home as td-authd shows it to this portal: read-only, its
/// top-level dot-directories covered (td-authd/DESIGN.md, "Portal file
/// preparation"). td-web chooses there, and its paths never leave the
/// portal: the files go as descriptors.
const WEB_HOST_HOME: &str = "/var/td-portal-files/1000/home";
/// The largest file handed to td-web, its own bound for a file.
const MAX_WEB_FILE: u64 = 16 << 20;
/// Where each chosen file's descriptor goes before the Request's
/// `Response`: a signal on the Request's path, `(u index, s name, h file)`.
const CHOSEN_INTERFACE: &str = "td.portal.Chosen";
const CHOSEN_MEMBER: &str = "File";
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(20);
const OWNER_MATCH: &str = "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged'";
pub const READY_MARKER: &str = "TD-PORTAL-READY namespaces=2 settings=11 version=1";
pub const REQUEST_READY_MARKER: &str = "TD-PORTAL-REQUEST-READY response=2";
pub const UNAVAILABLE_READY_MARKER: &str =
    "TD-PORTAL-UNAVAILABLE-READY interfaces=5 error=UnknownInterface";
const BACKGROUND_DENIAL_BODY: &[u8] = &[
    2, 0, 0, 0, 48, 0, 0, 0, 10, 0, 0, 0, 98, 97, 99, 107, 103, 114, 111, 117, 110, 100, 0, 1, 98,
    0, 0, 0, 0, 0, 0, 0, 9, 0, 0, 0, 97, 117, 116, 111, 115, 116, 97, 114, 116, 0, 1, 98, 0, 0, 0,
    0, 0, 0, 0, 0,
];

const INTROSPECTION_XML: &str = r#"<node>
  <interface name="td.Secret1">
    <method name="RetrieveMail"><arg type="s" name="account" direction="in"/><arg type="s" name="server" direction="in"/><arg type="s" name="username" direction="in"/><arg type="h" name="credential" direction="out"/><arg type="s" name="receipt" direction="out"/></method>
    <method name="Retrieve"><arg type="s" name="name" direction="in"/><arg type="h" name="credential" direction="out"/><arg type="s" name="receipt" direction="out"/></method>
    <method name="Received"><arg type="s" name="receipt" direction="in"/></method>
    <property name="version" type="u" access="read"/>
  </interface>
  <interface name="org.freedesktop.portal.Settings">
    <method name="ReadAll">
      <arg type="as" name="namespaces" direction="in"/>
      <arg type="a{sa{sv}}" name="value" direction="out"/>
    </method>
    <method name="Read">
      <arg type="s" name="namespace" direction="in"/>
      <arg type="s" name="key" direction="in"/>
      <arg type="v" name="value" direction="out"/>
    </method>
    <property name="version" type="u" access="read"/>
  </interface>
  <interface name="org.freedesktop.portal.Background">
    <method name="RequestBackground">
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="o" name="handle" direction="out"/>
    </method>
    <property name="version" type="u" access="read"/>
  </interface>
  <interface name="org.freedesktop.portal.FileChooser">
    <method name="OpenFile">
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="s" name="title" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="o" name="handle" direction="out"/>
    </method>
    <method name="SaveFile">
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="s" name="title" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="o" name="handle" direction="out"/>
    </method>
    <method name="SaveFiles">
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="s" name="title" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="o" name="handle" direction="out"/>
    </method>
    <property name="version" type="u" access="read"/>
  </interface>
  <interface name="org.freedesktop.portal.OpenURI">
    <method name="OpenURI">
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="s" name="uri" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="o" name="handle" direction="out"/>
    </method>
    <method name="OpenFile">
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="h" name="fd" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="o" name="handle" direction="out"/>
    </method>
    <property name="version" type="u" access="read"/>
  </interface>
  <interface name="org.freedesktop.DBus.Properties">
    <method name="Get"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="out"/></method>
    <method name="GetAll"><arg type="s" direction="in"/><arg type="a{sv}" direction="out"/></method>
    <method name="Set"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="in"/></method>
    <signal name="PropertiesChanged"><arg type="s"/><arg type="a{sv}"/><arg type="as"/></signal>
  </interface>
  <interface name="org.freedesktop.DBus.Introspectable">
    <method name="Introspect"><arg type="s" direction="out"/></method>
  </interface>
  <interface name="org.freedesktop.DBus.Peer">
    <method name="Ping"/>
  </interface>
</node>"#;

const REQUEST_INTROSPECTION_XML: &str = r#"<node>
  <interface name="org.freedesktop.portal.Request">
    <method name="Close"/>
    <signal name="Response"><arg type="u"/><arg type="a{sv}"/></signal>
  </interface>
  <interface name="org.freedesktop.DBus.Properties">
    <method name="Get"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="out"/></method>
    <method name="GetAll"><arg type="s" direction="in"/><arg type="a{sv}" direction="out"/></method>
    <method name="Set"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="in"/></method>
    <signal name="PropertiesChanged"><arg type="s"/><arg type="a{sv}"/><arg type="as"/></signal>
  </interface>
  <interface name="org.freedesktop.DBus.Introspectable">
    <method name="Introspect"><arg type="s" direction="out"/></method>
  </interface>
  <interface name="org.freedesktop.DBus.Peer"><method name="Ping"/></interface>
</node>"#;

const SESSION_INTROSPECTION_XML: &str = r#"<node>
  <interface name="org.freedesktop.portal.Session">
    <method name="Close"/>
    <signal name="Closed"><arg type="a{sv}"/></signal>
    <property name="version" type="u" access="read"/>
  </interface>
  <interface name="org.freedesktop.DBus.Properties">
    <method name="Get"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="out"/></method>
    <method name="GetAll"><arg type="s" direction="in"/><arg type="a{sv}" direction="out"/></method>
    <method name="Set"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="in"/></method>
    <signal name="PropertiesChanged"><arg type="s"/><arg type="a{sv}"/><arg type="as"/></signal>
  </interface>
  <interface name="org.freedesktop.DBus.Introspectable">
    <method name="Introspect"><arg type="s" direction="out"/></method>
  </interface>
  <interface name="org.freedesktop.DBus.Peer"><method name="Ping"/></interface>
</node>"#;

fn usage() -> String {
    "usage: td-portal supervise --bus PATH --settings PATH | \
     td-portal run --bus PATH --settings PATH --activation-token TOKEN | \
     td-portal probe --bus PATH --settings PATH | td-portal selftest"
        .into()
}

#[derive(Debug, Eq, PartialEq)]
struct Paths {
    bus: PathBuf,
    settings: PathBuf,
    token: Option<String>,
}

fn parse_paths(args: &[String], token_required: bool) -> Result<Paths, String> {
    let mut bus = None;
    let mut settings = None;
    let mut token = None;
    let mut at = 0usize;
    while at < args.len() {
        let flag = args
            .get(at)
            .ok_or_else(|| "a portal flag went missing".to_string())?;
        let value = args
            .get(at.saturating_add(1))
            .ok_or_else(|| format!("{flag} requires a value"))?;
        match flag.as_str() {
            "--bus" if bus.is_none() => bus = Some(PathBuf::from(value)),
            "--settings" if settings.is_none() => settings = Some(PathBuf::from(value)),
            "--activation-token" if token.is_none() => token = Some(value.clone()),
            "--bus" | "--settings" | "--activation-token" => {
                return Err(format!("duplicate portal flag {flag}"))
            }
            _ => return Err(format!("unrecognised portal flag {flag:?}")),
        }
        at = at.saturating_add(2);
    }
    let bus = bus.ok_or_else(|| "--bus is required".to_string())?;
    let settings = settings.ok_or_else(|| "--settings is required".to_string())?;
    if !bus.is_absolute() || !settings.is_absolute() {
        return Err("portal bus and settings paths must be absolute".into());
    }
    match (token_required, token.as_deref()) {
        (true, Some(value)) if valid_token(value) => {}
        (true, Some(_)) => return Err("the activation token is not 32 lowercase hex bytes".into()),
        (true, None) => return Err("--activation-token is required".into()),
        (false, Some(_)) => return Err("--activation-token is valid only for run".into()),
        (false, None) => {}
    }
    Ok(Paths {
        bus,
        settings,
        token,
    })
}

fn valid_token(token: &str) -> bool {
    token.len() == ACTIVATION_TOKEN_BYTES
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn current_uid() -> Result<u32, String> {
    fs::metadata("/proc/self")
        .map(|metadata| metadata.uid())
        .map_err(|error| format!("cannot identify td-portal through /proc/self: {error}"))
}

struct Timed<'a> {
    stream: &'a UnixStream,
    until: Instant,
}

impl Timed<'_> {
    fn left(&self) -> io::Result<Duration> {
        self.until
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "the D-Bus exchange timed out"))
    }
}

impl Read for Timed<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.left()?))?;
        (&*self.stream).read(buffer)
    }
}

impl Write for Timed<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.left()?))?;
        (&*self.stream).write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.stream).flush()
    }
}

struct Connection {
    stream: UnixStream,
    serial: u32,
    unique: Option<String>,
    until: Option<Instant>,
    setup_events: Vec<IncomingFrame>,
}

#[derive(Debug)]
struct Reply {
    endian: Endian,
    sender: String,
    signature: String,
    body: Vec<u8>,
}

#[derive(Debug)]
struct RemoteError {
    endian: Endian,
    sender: String,
    name: Option<String>,
    signature: String,
    body: Vec<u8>,
}

#[derive(Debug)]
enum CallOutcome {
    Return(Reply),
    Error(RemoteError),
}

struct CallGuard<'a> {
    signature: &'a str,
    early_response_path: Option<&'a str>,
}

enum IncomingFrame {
    Descriptors {
        bytes: Vec<u8>,
        count: u32,
        files: Vec<fs::File>,
    },
    Message(Vec<u8>),
    Oversized {
        total: usize,
        call: Option<OversizedCall>,
    },
}

#[derive(Debug, Eq, PartialEq)]
struct OversizedCall {
    endian: Endian,
    serial: u32,
    sender: String,
}

impl Reply {
    fn values(&self) -> io::Result<Vec<Value<'_>>> {
        wire::read_body(&self.body, &self.signature, self.endian, Limits::NO_FDS)
            .map_err(wire_error)
    }

    fn no_body(&self) -> io::Result<()> {
        if self.signature.is_empty() && self.body.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "expected an empty reply, got signature {:?} and {} body bytes",
                self.signature,
                self.body.len()
            )))
        }
    }

    fn one_string(&self) -> io::Result<String> {
        if self.signature != "s" {
            return Err(io::Error::other(format!(
                "expected a string reply, got {:?}",
                self.signature
            )));
        }
        let values = self.values()?;
        match values.as_slice() {
            [Value::Str(text)] => Ok((*text).to_string()),
            _ => Err(io::Error::other("the string reply body has another shape")),
        }
    }

    fn one_object_path(&self) -> io::Result<String> {
        if self.signature != "o" {
            return Err(io::Error::other(format!(
                "expected an object-path reply, got {:?}",
                self.signature
            )));
        }
        let values = self.values()?;
        match values.as_slice() {
            [Value::ObjectPath(path)] => Ok((*path).to_string()),
            _ => Err(io::Error::other(
                "the object-path reply body has another shape",
            )),
        }
    }

    fn one_u32(&self) -> io::Result<u32> {
        if self.signature != "u" {
            return Err(io::Error::other(format!(
                "expected a uint32 reply, got {:?}",
                self.signature
            )));
        }
        let values = self.values()?;
        match values.as_slice() {
            [Value::Uint32(value)] => Ok(*value),
            _ => Err(io::Error::other("the uint32 reply body has another shape")),
        }
    }
}

impl RemoteError {
    fn values(&self) -> io::Result<Vec<Value<'_>>> {
        wire::read_body(&self.body, &self.signature, self.endian, Limits::NO_FDS)
            .map_err(wire_error)
    }

    fn is_exact_string(&self, name: &str, text: &str) -> io::Result<bool> {
        if self.name.as_deref() != Some(name) || self.signature != "s" {
            return Ok(false);
        }
        let values = self.values()?;
        Ok(matches!(values.as_slice(), [Value::Str(value)] if *value == text))
    }

    fn diagnostic(&self, member: &str) -> String {
        let name = self.name.as_deref().unwrap_or("an unnamed D-Bus error");
        let text = if self.signature == "s" {
            self.values()
                .ok()
                .and_then(|values| match values.as_slice() {
                    [Value::Str(text)] => Some(*text),
                    _ => None,
                })
        } else {
            None
        };
        match text {
            Some(text) if !text.is_empty() => format!(
                "{member} was refused as {name}: {}",
                escape_diagnostic(text)
            ),
            _ => format!(
                "{member} was refused as {name} with signature {:?} and {} body bytes",
                self.signature,
                self.body.len()
            ),
        }
    }
}

fn escape_diagnostic(text: &str) -> String {
    text.chars().flat_map(char::escape_default).collect()
}

impl Connection {
    fn open(socket: &Path, uid: u32) -> io::Result<Self> {
        let until = Instant::now()
            .checked_add(EXCHANGE_TIMEOUT)
            .ok_or_else(|| io::Error::other("the D-Bus deadline is not representable"))?;
        let stream = bus_client::connect_within(socket, EXCHANGE_TIMEOUT, "td-portal-connect")
            .map_err(|error| {
                io::Error::other(format!(
                    "connect to session bus {}: {error}",
                    socket.display()
                ))
            })?;
        let mut connection = Self {
            stream,
            serial: 0,
            unique: None,
            until: Some(until),
            setup_events: Vec::new(),
        };
        connection.handshake(uid)?;
        let hello = connection.call(BUS_NAME, BUS_PATH, BUS_NAME, "Hello", "", |_| Ok(()))?;
        let unique = hello.one_string()?;
        if !name::valid_unique_name(&unique) {
            return Err(io::Error::other("Hello returned a malformed unique name"));
        }
        connection.unique = Some(unique);
        Ok(connection)
    }

    fn timed(&self) -> io::Result<Timed<'_>> {
        let until = self
            .until
            .ok_or_else(|| io::Error::other("the setup deadline is no longer active"))?;
        Ok(Timed {
            stream: &self.stream,
            until,
        })
    }

    fn handshake(&mut self, uid: u32) -> io::Result<()> {
        self.timed()?
            .write_all(bus_client::auth_line(uid).as_bytes())?;
        let line = self.read_line()?;
        if !line.starts_with("OK ") {
            return Err(io::Error::other(format!(
                "the session bus refused this identity: {}",
                line.trim()
            )));
        }
        self.timed()?.write_all(b"NEGOTIATE_UNIX_FD\r\n")?;
        if self.read_line()? != "AGREE_UNIX_FD\r" {
            return Err(io::Error::other("the bus refused descriptor transfer"));
        }
        self.timed()?.write_all(b"BEGIN\r\n")
    }

    fn read_line(&mut self) -> io::Result<String> {
        let mut line = Vec::new();
        loop {
            let mut one = [0u8; 1];
            self.timed()?.read_exact(&mut one)?;
            let [byte] = one;
            if byte == b'\n' {
                break;
            }
            if line.len() >= 512 {
                return Err(io::Error::other("the bus sent an oversized handshake line"));
            }
            line.push(byte);
        }
        String::from_utf8(line)
            .map_err(|_| io::Error::other("the bus sent a non-UTF-8 handshake line"))
    }

    fn next_serial(&mut self) -> io::Result<u32> {
        next_serial_value(&mut self.serial)
    }

    fn call<F>(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        signature: &str,
        fill: F,
    ) -> io::Result<Reply>
    where
        F: FnOnce(&mut Writer) -> Result<(), WireError>,
    {
        self.call_guarded(
            destination,
            path,
            interface,
            member,
            CallGuard {
                signature,
                early_response_path: None,
            },
            fill,
        )
    }

    fn call_outcome<F>(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        signature: &str,
        fill: F,
    ) -> io::Result<CallOutcome>
    where
        F: FnOnce(&mut Writer) -> Result<(), WireError>,
    {
        self.call_outcome_guarded(
            destination,
            path,
            interface,
            member,
            CallGuard {
                signature,
                early_response_path: None,
            },
            fill,
        )
    }

    fn call_guarded<F>(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        guard: CallGuard<'_>,
        fill: F,
    ) -> io::Result<Reply>
    where
        F: FnOnce(&mut Writer) -> Result<(), WireError>,
    {
        match self.call_outcome_guarded(destination, path, interface, member, guard, fill)? {
            CallOutcome::Return(reply) => Ok(reply),
            CallOutcome::Error(error) => Err(io::Error::other(error.diagnostic(member))),
        }
    }

    fn call_outcome_guarded<F>(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        guard: CallGuard<'_>,
        fill: F,
    ) -> io::Result<CallOutcome>
    where
        F: FnOnce(&mut Writer) -> Result<(), WireError>,
    {
        let serial = self.next_serial()?;
        let frame = message::Builder::method_call(Endian::Little, path, Some(interface), member)
            .destination(destination)
            .serial(serial)
            .body(guard.signature, fill)
            .map_err(wire_error)?
            .encode()
            .map_err(message_error)?;
        self.timed()?.write_all(&frame)?;
        for _ in 0..=MAX_UNRELATED_MESSAGES {
            let bytes = match read_frame(&mut self.timed()?)? {
                IncomingFrame::Descriptors { .. } => {
                    return Err(io::Error::other("unexpected descriptors during setup"));
                }
                IncomingFrame::Message(bytes) => bytes,
                IncomingFrame::Oversized { total, .. } => {
                    return Err(io::Error::other(format!(
                        "the D-Bus reply is {total} bytes, over the {MAX_PORTAL_FRAME}-byte portal ceiling"
                    )))
                }
            };
            let (reply, consumed) = match message::decode(&bytes, 0) {
                // Setup reads plainly, which closes a call's descriptors: it
                // is answered once setup ends as one that arrived without
                // them, rather than ending the service.
                Err(message::MessageError::FdCountMismatch) => {
                    let count = declared_descriptors(&bytes).ok_or_else(|| {
                        io::Error::other("a D-Bus frame declares descriptors it cannot carry")
                    })?;
                    if self.setup_events.len() == MAX_QUEUED_SERVICE_EVENTS {
                        return Err(io::Error::other("too many portal events during setup"));
                    }
                    self.setup_events.push(IncomingFrame::Descriptors {
                        bytes,
                        count,
                        files: Vec::new(),
                    });
                    continue;
                }
                decoded => decoded.map_err(message_error)?,
            };
            if consumed != bytes.len() {
                return Err(io::Error::other("a D-Bus frame carried trailing bytes"));
            }
            if guard.early_response_path.is_some_and(|path| {
                is_directed_request_response(&reply, path, self.unique.as_deref())
            }) {
                return Err(io::Error::other(
                    "Request.Response arrived before its method reply",
                ));
            }
            if matches!(reply.kind, MessageType::MethodCall | MessageType::Signal) {
                if self.setup_events.len() == MAX_QUEUED_SERVICE_EVENTS {
                    return Err(io::Error::other("too many portal events during setup"));
                }
                self.setup_events.push(IncomingFrame::Message(bytes));
                continue;
            }
            if reply.fields.reply_serial != Some(serial) {
                continue;
            }
            let sender = reply
                .fields
                .sender
                .ok_or_else(|| io::Error::other("a D-Bus reply has no authenticated sender"))?;
            if destination == BUS_NAME && sender != BUS_NAME {
                continue;
            }
            if let Some(unique) = &self.unique {
                if reply.fields.destination != Some(unique.as_str()) {
                    continue;
                }
            }
            if reply.kind == MessageType::Error {
                return Ok(CallOutcome::Error(RemoteError {
                    endian: reply.endian,
                    sender: sender.to_string(),
                    name: reply.fields.error_name.map(str::to_string),
                    signature: reply.fields.signature.unwrap_or("").to_string(),
                    body: reply.body_bytes().to_vec(),
                }));
            }
            if reply.kind != MessageType::MethodReturn {
                continue;
            }
            return Ok(CallOutcome::Return(Reply {
                endian: reply.endian,
                sender: sender.to_string(),
                signature: reply.fields.signature.unwrap_or("").to_string(),
                body: reply.body_bytes().to_vec(),
            }));
        }
        Err(io::Error::other(format!(
            "the session bus sent no reply to {member} after {MAX_UNRELATED_MESSAGES} unrelated messages"
        )))
    }

    fn wait_request_response(&mut self, path: &str, portal_sender: &str) -> io::Result<Reply> {
        for _ in 0..=MAX_UNRELATED_MESSAGES {
            let bytes = match read_frame(&mut self.timed()?)? {
                IncomingFrame::Descriptors { .. } => {
                    return Err(io::Error::other("unexpected descriptors during setup"))
                }
                IncomingFrame::Message(bytes) => bytes,
                IncomingFrame::Oversized { total, .. } => {
                    return Err(io::Error::other(format!(
                        "the Request.Response is {total} bytes, over the portal ceiling"
                    )))
                }
            };
            let (signal, consumed) = message::decode(&bytes, 0).map_err(message_error)?;
            if consumed != bytes.len() {
                return Err(io::Error::other("a D-Bus signal carried trailing bytes"));
            }
            if signal.kind != MessageType::Signal
                || signal.fields.path != Some(path)
                || signal.fields.interface != Some(handles::REQUEST_INTERFACE)
                || signal.fields.member != Some("Response")
                || signal.fields.sender != Some(portal_sender)
            {
                continue;
            }
            let unique = self
                .unique
                .as_deref()
                .ok_or_else(|| io::Error::other("the portal probe has no unique name"))?;
            if signal.fields.destination != Some(unique) {
                return Err(io::Error::other(
                    "Request.Response was not directed to its caller",
                ));
            }
            return Ok(Reply {
                endian: signal.endian,
                sender: portal_sender.to_string(),
                signature: signal.fields.signature.unwrap_or("").to_string(),
                body: signal.body_bytes().to_vec(),
            });
        }
        Err(io::Error::other(format!(
            "the session bus sent no Request.Response after {MAX_UNRELATED_MESSAGES} unrelated messages"
        )))
    }

    fn finish_setup(&mut self) -> io::Result<()> {
        self.stream.set_read_timeout(None)?;
        self.stream.set_write_timeout(None)?;
        self.until = None;
        Ok(())
    }

    fn write_frame(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stream.write_all(bytes)
    }

    fn service_reader(&self) -> io::Result<UnixStream> {
        self.stream.try_clone()
    }
}

fn is_directed_request_response(
    message: &Message<'_>,
    path: &str,
    destination: Option<&str>,
) -> bool {
    message.kind == MessageType::Signal
        && message.fields.path == Some(path)
        && message.fields.interface == Some(handles::REQUEST_INTERFACE)
        && message.fields.member == Some("Response")
        && message.fields.destination == destination
}

fn next_serial_value(serial: &mut u32) -> io::Result<u32> {
    *serial = serial
        .checked_add(1)
        .ok_or_else(|| io::Error::other("this D-Bus connection ran out of serials"))?;
    Ok(*serial)
}

/// The descriptor count a frame read without its descriptors declares.
fn declared_descriptors(bytes: &[u8]) -> Option<u32> {
    (1..=message::MAX_FDS_PER_MESSAGE).find(|&count| {
        !matches!(
            message::decode(bytes, count),
            Err(message::MessageError::FdCountMismatch)
        )
    })
}

fn read_frame(reader: &mut impl Read) -> io::Result<IncomingFrame> {
    let mut head = [0u8; message::HEADER_LEN];
    reader.read_exact(&mut head)?;
    let total = message::frame_len(&head)
        .map_err(message_error)?
        .ok_or_else(|| io::Error::other("a complete D-Bus header has no frame length"))?;
    if total > MAX_PORTAL_FRAME {
        let endian = Endian::from_byte(head[0])
            .ok_or_else(|| io::Error::other("an oversized D-Bus frame has bad endianness"))?;
        let mut fixed = wire::Reader::at(&head, 4, endian);
        let body_len = usize::try_from(fixed.u32().map_err(wire_error)?)
            .map_err(|_| io::Error::other("an oversized D-Bus body does not fit in usize"))?;
        let body_start = total
            .checked_sub(body_len)
            .ok_or_else(|| io::Error::other("an oversized D-Bus frame is shorter than its body"))?;
        if body_start < head.len() {
            return Err(io::Error::other(
                "an oversized D-Bus frame is shorter than its fixed header",
            ));
        }
        let mut prefix = Vec::with_capacity(body_start);
        prefix.extend_from_slice(&head);
        prefix.resize(body_start, 0);
        let tail = prefix
            .get_mut(head.len()..)
            .ok_or_else(|| io::Error::other("an oversized D-Bus header tail went missing"))?;
        reader.read_exact(tail)?;
        let call = oversized_call(&prefix, endian)?;
        let body_len = u64::try_from(body_len)
            .map_err(|_| io::Error::other("an oversized D-Bus body does not fit in u64"))?;
        let mut bounded = reader.take(body_len);
        let drained = io::copy(&mut bounded, &mut io::sink())?;
        if drained != body_len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "an oversized D-Bus frame ended before its declared length",
            ));
        }
        return Ok(IncomingFrame::Oversized { total, call });
    }
    let mut frame = Vec::with_capacity(total);
    frame.extend_from_slice(&head);
    let remaining = total
        .checked_sub(head.len())
        .ok_or_else(|| io::Error::other("a D-Bus frame is shorter than its fixed header"))?;
    frame.resize(total, 0);
    let tail = frame
        .get_mut(head.len()..)
        .ok_or_else(|| io::Error::other("the D-Bus frame tail went missing"))?;
    if tail.len() != remaining {
        return Err(io::Error::other(
            "the D-Bus frame length changed while reading",
        ));
    }
    reader.read_exact(tail)?;
    Ok(IncomingFrame::Message(frame))
}

#[cfg(test)]
fn read_service_frame(reader: &mut impl Read) -> io::Result<IncomingFrame> {
    loop {
        match read_frame(reader)? {
            frame @ (IncomingFrame::Message(_) | IncomingFrame::Descriptors { .. }) => {
                return Ok(frame)
            }
            frame @ IncomingFrame::Oversized { call: Some(_), .. } => return Ok(frame),
            IncomingFrame::Oversized { call: None, .. } => {}
        }
    }
}

fn oversized_call(prefix: &[u8], endian: Endian) -> io::Result<Option<OversizedCall>> {
    if prefix.get(1).copied() != Some(MessageType::MethodCall.code())
        || prefix
            .get(2)
            .is_some_and(|flags| flags & message::FLAG_NO_REPLY_EXPECTED != 0)
    {
        return Ok(None);
    }
    let mut serial_reader = wire::Reader::at(prefix, 8, endian);
    let serial = serial_reader.u32().map_err(wire_error)?;
    if serial == 0 {
        return Err(io::Error::other("an oversized D-Bus call has serial zero"));
    }
    let mut fields_reader = wire::Reader::at(prefix, 12, endian);
    let fields = fields_reader
        .value(
            "a(yv)",
            Limits {
                fds: message::MAX_FDS_PER_MESSAGE,
            },
        )
        .map_err(wire_error)?
        .as_seq()
        .ok_or_else(|| io::Error::other("an oversized D-Bus call has malformed fields"))?;
    let mut sender = None;
    for entry in fields
        .values(wire::MAX_CONTAINER_ELEMENTS)
        .map_err(wire_error)?
    {
        let pair = entry
            .as_seq()
            .ok_or_else(|| io::Error::other("an oversized D-Bus field is not a structure"))?
            .values(2)
            .map_err(wire_error)?;
        let Some(Value::Byte(code)) = pair.first() else {
            return Err(io::Error::other(
                "an oversized D-Bus field has no byte code",
            ));
        };
        if *code != message::FieldCode::Sender.code() {
            continue;
        }
        if sender.is_some() {
            return Err(io::Error::other(
                "an oversized D-Bus call repeats its sender",
            ));
        }
        let variant = pair
            .get(1)
            .and_then(Value::as_seq)
            .ok_or_else(|| io::Error::other("an oversized D-Bus sender is not a variant"))?;
        if variant.signature() != message::FieldCode::Sender.signature() {
            return Err(io::Error::other(
                "an oversized D-Bus sender has the wrong type",
            ));
        }
        let values = variant.values(1).map_err(wire_error)?;
        let text = values
            .first()
            .and_then(Value::as_str)
            .ok_or_else(|| io::Error::other("an oversized D-Bus sender is not a string"))?;
        if !text.starts_with(':') || !name::valid_bus_name(text) {
            return Err(io::Error::other(
                "an oversized D-Bus call has an invalid sender",
            ));
        }
        sender = Some((*text).to_string());
    }
    let sender = sender
        .ok_or_else(|| io::Error::other("the broker forwarded an oversized call with no sender"))?;
    Ok(Some(OversizedCall {
        endian,
        serial,
        sender,
    }))
}

fn message_error(error: message::MessageError) -> io::Error {
    io::Error::other(format!("malformed D-Bus message: {error}"))
}

fn wire_error(error: WireError) -> io::Error {
    io::Error::other(format!("malformed D-Bus value: {error}"))
}

fn prepare(connection: &mut Connection) -> io::Result<String> {
    connection
        .call(
            BUS_NAME,
            PORTAL_ACTIVATION_PATH,
            PORTAL_ACTIVATION_INTERFACE,
            "Prepare",
            "as",
            |writer| writer.array("s", |writer| writer.string(PORTAL_NAME)),
        )?
        .one_string()
}

fn activate(connection: &mut Connection, token: &str) -> io::Result<()> {
    connection
        .call(
            BUS_NAME,
            PORTAL_ACTIVATION_PATH,
            PORTAL_ACTIVATION_INTERFACE,
            "Activate",
            "s",
            |writer| writer.string(token),
        )?
        .no_body()
}

fn request_name(connection: &mut Connection) -> io::Result<()> {
    let reply = connection.call(
        BUS_NAME,
        BUS_PATH,
        BUS_NAME,
        "RequestName",
        "su",
        |writer| {
            writer.string(PORTAL_NAME)?;
            writer.uint32(REQUEST_NAME_DO_NOT_QUEUE);
            Ok(())
        },
    )?;
    match reply.one_u32()? {
        REQUEST_NAME_PRIMARY_OWNER => Ok(()),
        other => Err(io::Error::other(format!(
            "RequestName returned {other}, not PRIMARY_OWNER"
        ))),
    }
}

fn subscribe_to_owner_departures(connection: &mut Connection) -> io::Result<()> {
    connection
        .call(BUS_NAME, BUS_PATH, BUS_NAME, "AddMatch", "s", |writer| {
            writer.string(OWNER_MATCH)
        })?
        .no_body()
}

fn child_argv(paths: &Paths, token: &str) -> Vec<OsString> {
    vec![
        OsString::from("exec-service-as"),
        OsString::from(PORTAL_USER),
        OsString::from("--"),
        OsString::from(PORTAL_PROGRAM),
        OsString::from("run"),
        OsString::from("--bus"),
        paths.bus.as_os_str().to_os_string(),
        OsString::from("--settings"),
        paths.settings.as_os_str().to_os_string(),
        OsString::from("--activation-token"),
        OsString::from(token),
    ]
}

fn supervise(paths: &Paths) -> Result<(), String> {
    if current_uid()? != 0 {
        return Err("td-portal supervise must run as root".into());
    }
    Settings::load(&paths.settings)?;
    let mut connection = Connection::open(&paths.bus, 0)
        .map_err(|error| format!("cannot prepare portal activation: {error}"))?;
    let token = prepare(&mut connection)
        .map_err(|error| format!("cannot prepare portal activation: {error}"))?;
    if !valid_token(&token) {
        return Err("the broker returned a malformed portal activation token".into());
    }
    connection
        .finish_setup()
        .map_err(|error| format!("cannot retain the portal supervisor connection: {error}"))?;
    let mut child = Command::new(PORTAL_LOGIN)
        .args(child_argv(paths, &token))
        .spawn()
        .map_err(|error| format!("cannot start the unprivileged portal child: {error}"))?;
    let status = child
        .wait()
        .map_err(|error| format!("cannot wait for the portal child: {error}"))?;
    Err(format!(
        "the portal child exited unexpectedly with {status}"
    ))
}

fn run(paths: &Paths) -> Result<(), String> {
    if current_uid()? != PORTAL_UID {
        return Err(format!("td-portal run must run as uid {PORTAL_UID}"));
    }
    let settings = Settings::load(&paths.settings)?;
    let token = paths
        .token
        .as_deref()
        .ok_or_else(|| "the portal child has no activation token".to_string())?;
    let mut connection = Connection::open(&paths.bus, PORTAL_UID)
        .map_err(|error| format!("cannot connect the portal child to the session bus: {error}"))?;
    activate(&mut connection, token)
        .map_err(|error| format!("cannot activate the portal child: {error}"))?;
    request_name(&mut connection).map_err(|error| format!("cannot own {PORTAL_NAME}: {error}"))?;
    subscribe_to_owner_departures(&mut connection)
        .map_err(|error| format!("cannot subscribe to caller departures: {error}"))?;
    connection
        .finish_setup()
        .map_err(|error| format!("cannot enter portal service mode: {error}"))?;
    serve(&mut connection, &settings, app_policy::load_session()?)
        .map_err(|error| format!("the portal service connection ended: {error}"))
}

fn serve(
    connection: &mut Connection,
    settings: &Settings,
    application_policy: app_policy::Policy,
) -> io::Result<()> {
    let reader = connection.service_reader()?;
    let (sender, receiver) = mpsc::sync_channel(MAX_QUEUED_SERVICE_EVENTS);
    let bus_sender = sender.clone();
    thread::Builder::new()
        .name("td-portal-bus-reader".into())
        .spawn(move || {
            let mut reader = secret::DescriptorReader::new(reader);
            loop {
                let event = read_frame(&mut reader).and_then(|frame| reader.finish(frame));
                let terminal = event.is_err();
                if bus_sender.send(ServiceEvent::Bus(event)).is_err() || terminal {
                    break;
                }
            }
        })
        .map_err(|error| io::Error::other(format!("start portal bus reader: {error}")))?;
    let audit_sender = sender.clone();
    thread::Builder::new()
        .name("td-portal-owner-audit".into())
        .spawn(move || loop {
            thread::sleep(OWNER_AUDIT_INTERVAL);
            if audit_sender.send(ServiceEvent::Audit).is_err() {
                break;
            }
        })
        .map_err(|error| io::Error::other(format!("start portal owner audit: {error}")))?;
    let mut state = ServiceState {
        application_policy: Some(application_policy),
        typeface: td_ui::pinned_face::load_or_note(
            "td-portal",
            std::env::var_os(td_ui::pinned_face::SETTING).as_deref(),
        ),
        ..ServiceState::default()
    };
    state.chooser_events = Some(mpsc::SyncSender::clone(&sender));
    // td-pdf-view's view is cleared too, where root has made it; where it
    // has not, a PDF is offered to Firefox alone.
    if let Err(why) = state.pdf_handoff.0.clear() {
        eprintln!("td-portal: a PDF is offered to Firefox alone: {why}");
    }
    if let Err(why) = state.handoff.clear() {
        eprintln!("td-portal: OpenFile is unavailable: {why}");
    }
    // Calls can precede the reply that grants our public name.
    for frame in std::mem::take(&mut connection.setup_events) {
        consume_bus_frame(connection, settings, &mut state, &sender, frame)?;
    }
    loop {
        let event = receiver
            .recv()
            .map_err(|_| io::Error::other("all portal service workers stopped"))?;
        match event {
            ServiceEvent::Audit => {
                secret::expire(connection, &mut state)?;
                open_uri::expire(connection, &mut state)?;
                open_uri::look_for_picked(connection, &mut state)?;
                begin_active_audit(connection, &mut state)?;
                continue;
            }
            ServiceEvent::Chooser { key, notice } => {
                open_uri::chooser_notice(connection, &mut state, key, notice)?;
                continue;
            }
            ServiceEvent::Copied {
                key,
                handler,
                name,
                result,
            } => {
                open_uri::copied(connection, &mut state, key, handler, name, result)?;
                continue;
            }
            ServiceEvent::Dialog { path, notice } => {
                consume_dialog_notice(connection, &mut state, &path, notice)?;
                continue;
            }
            ServiceEvent::Bus(Err(error)) => return Err(error),
            ServiceEvent::Bus(Ok(frame)) => {
                consume_bus_frame(connection, settings, &mut state, &sender, frame)?;
            }
        }
    }
}

enum ServiceEvent {
    Bus(io::Result<IncomingFrame>),
    Audit,
    Dialog {
        path: String,
        notice: dialog::Notice,
    },
    /// An open-with request's progress, keyed as `open_uri` keyed it.
    Chooser {
        key: u32,
        notice: chooser::Notice,
    },
    /// A worker's copy of an OpenFile file, keyed as `open_uri` keyed it.
    Copied {
        key: u32,
        handler: open_uri::Handler,
        name: String,
        result: Result<handoff::Copied, &'static str>,
    },
}

#[derive(Debug)]
struct PendingOpen {
    endian: Endian,
    call_serial: u32,
    owner: String,
    wants_reply: bool,
    token: String,
    title: String,
    parent_handle: String,
    mode: file_chooser::Mode,
    accept_label: Option<String>,
    filter: Option<file_chooser::FileFilter>,
    /// The caller asked for the files as descriptors (`td.descriptors`).
    descriptors: bool,
}

#[derive(Debug)]
struct ActiveDialog {
    owner: String,
    endian: Endian,
    cancel: Option<UnixStream>,
    presented: bool,
    cancelled: bool,
    filter: Option<file_chooser::FileFilter>,
    /// The files go to the caller as descriptors, one a message, not as
    /// URIs: td-web's request.
    descriptors: bool,
}

/// Starts an open-with request's worker, its notices reaching the service
/// loop under `key`.
type ChooserStartFn =
    fn(chooser::ChooserConfig, u32, &mpsc::SyncSender<ServiceEvent>) -> Result<(), String>;

struct ChooserStart(ChooserStartFn);

impl Default for ChooserStart {
    fn default() -> Self {
        Self(start_chooser)
    }
}

fn start_chooser(
    config: chooser::ChooserConfig,
    key: u32,
    events: &mpsc::SyncSender<ServiceEvent>,
) -> Result<(), String> {
    let events = mpsc::SyncSender::clone(events);
    chooser::spawn(config, move |notice| {
        events
            .send(ServiceEvent::Chooser { key, notice })
            .map_err(|_| "the portal service stopped".into())
    })
}

#[derive(Default)]
struct ServiceState {
    application_policy: Option<app_policy::Policy>,
    secrets: BTreeMap<u32, secret::Pending>,
    notebook_secrets: Vec<secret::NotebookPending>,
    secret_receipts: BTreeMap<String, secret::Receipt>,
    open_uris: BTreeMap<u32, open_uri::Pending>,
    /// Expired browser calls by serial, with the browser's unique name.
    open_uri_stale: BTreeMap<u32, String>,
    /// OpenFile's copies for Firefox.
    handoff: handoff::Handoff,
    /// OpenFile's copies for td-pdf-view.
    pdf_handoff: handoff::PdfHandoff,
    /// The one worker that copies a large file, until its result is taken.
    copy_worker: Option<open_uri::CopyWorker>,
    handles: Handles,
    pending: BTreeMap<u32, PendingOpen>,
    pending_audits: BTreeMap<u32, String>,
    active: BTreeMap<String, ActiveDialog>,
    connector: Arc<AtomicBool>,
    /// Where an open-with request's worker reports, once the service runs.
    chooser_events: Option<mpsc::SyncSender<ServiceEvent>>,
    /// The open-with requests' own connect lane, beside the dialog's.
    chooser_connector: Arc<AtomicBool>,
    /// Callers whose last card closed without a pick, and when: one slot
    /// a caller, the oldest given up for a new one.
    chooser_unpicked: [Option<(u64, Instant)>; CHOOSER_CALLERS],
    /// What starts an open-with request's worker; a test plays it.
    start_chooser: ChooserStart,
    /// The outline face, read once at startup; each dialog draws with its
    /// own copy.
    typeface: Option<td_ui::typeface::Typeface>,
    /// Where each FileChooser caller chooses; a test names its own.
    roots: ChooserRoots,
}

/// Firefox's Downloads view and its guest path, and the home view td-web
/// chooses in.
struct ChooserRoots {
    downloads: (PathBuf, PathBuf),
    home: PathBuf,
}

impl Default for ChooserRoots {
    fn default() -> Self {
        Self {
            downloads: (
                PathBuf::from(FIREFOX_HOST_DOWNLOADS),
                PathBuf::from(FIREFOX_GUEST_DOWNLOADS),
            ),
            home: PathBuf::from(WEB_HOST_HOME),
        }
    }
}

fn consume_bus_frame(
    connection: &mut Connection,
    settings: &Settings,
    state: &mut ServiceState,
    events: &mpsc::SyncSender<ServiceEvent>,
    frame: IncomingFrame,
) -> io::Result<()> {
    let frame = match frame {
        IncomingFrame::Descriptors {
            bytes,
            count,
            files,
        } => {
            let (call, _) = message::decode(&bytes, count).map_err(message_error)?;
            if open_uri::is_open_file(&call) {
                return open_uri::begin_file(connection, state, &call, files);
            }
            drop(files);
            if call.kind == MessageType::MethodCall
                && call.flags & message::FLAG_NO_REPLY_EXPECTED == 0
            {
                let owner = call
                    .fields
                    .sender
                    .ok_or_else(|| io::Error::other("descriptor call has no sender"))?;
                let serial = connection.next_serial()?;
                connection.write_frame(&invalid_args(
                    &call,
                    serial,
                    owner,
                    "this portal method accepts no descriptors",
                )?)?;
            }
            return Ok(());
        }
        IncomingFrame::Message(frame) => frame,
        IncomingFrame::Oversized {
            call: Some(call), ..
        } => {
            let serial = connection.next_serial()?;
            let reply = method_error(
                call.endian,
                serial,
                call.serial,
                &call.sender,
                "org.freedesktop.DBus.Error.LimitsExceeded",
                "the call is over the portal's decoded-frame ceiling",
            )?;
            connection.write_frame(&reply)?;
            return Ok(());
        }
        IncomingFrame::Oversized { call: None, .. } => return Ok(()),
    };
    let (incoming, consumed) = message::decode(&frame, 0).map_err(message_error)?;
    if consumed != frame.len() {
        return Err(io::Error::other("a portal call carried trailing bytes"));
    }
    if secret::identity_reply(connection, state, &incoming)?
        || open_uri::reply(connection, state, &incoming)?
        || consume_active_audit_reply(connection, state, &incoming)?
        || consume_identity_reply(connection, state, events, &incoming)?
    {
        return Ok(());
    }
    if secret::acknowledge(connection, state, &incoming)? {
        return Ok(());
    }
    if secret::is_call(&incoming) {
        secret::begin(connection, state, &incoming)?;
        return Ok(());
    }
    if is_open_file_call(&incoming) {
        begin_open_file(connection, state, &incoming)?;
        return Ok(());
    }
    if open_uri::is_call(&incoming) {
        return open_uri::begin(connection, state, &incoming);
    }
    if open_uri::is_open_file(&incoming) {
        return open_uri::refuse_open_file(connection, &incoming);
    }
    // A handler the person picked on the open-with card may have just
    // taken its name.
    if name_acquired(&incoming) {
        open_uri::look_for_picked(connection, state)?;
    }
    let departed = owner_departure(&incoming)?.map(str::to_string);
    let outbound = dispatch(
        &incoming,
        settings,
        &mut state.handles,
        &mut connection.serial,
    )?;
    for frame in &outbound.frames {
        connection.write_frame(frame)?;
    }
    if let Some(path) = outbound.retire {
        if !state.handles.retire(&path) {
            return Err(io::Error::other(
                "a completed portal handle disappeared before retirement",
            ));
        }
        cancel_dialog(state, &path)?;
        open_uri::close(state, &path);
    }
    if let Some(owner) = departed {
        state.pending.retain(|_, pending| pending.owner != owner);
        state.secrets.retain(|_, pending| pending.owner != owner);
        secret::depart(state, &owner);
        open_uri::depart(state, &owner);
        state
            .secret_receipts
            .retain(|_, receipt| receipt.owner != owner);
        let paths = state
            .active
            .iter()
            .filter_map(|(path, active)| (active.owner == owner).then_some(path.clone()))
            .collect::<Vec<_>>();
        for path in paths {
            cancel_dialog(state, &path)?;
        }
    }
    Ok(())
}

fn is_open_file_call(call: &Message<'_>) -> bool {
    call.kind == MessageType::MethodCall
        && call.fields.path == Some(PORTAL_PATH)
        && call.fields.interface == Some(FILE_CHOOSER_INTERFACE)
        && call.fields.member == Some("OpenFile")
}

fn begin_open_file(
    connection: &mut Connection,
    state: &mut ServiceState,
    call: &Message<'_>,
) -> io::Result<()> {
    let wants_reply = call.flags & message::FLAG_NO_REPLY_EXPECTED == 0;
    let owner = call
        .fields
        .sender
        .ok_or_else(|| io::Error::other("the broker forwarded OpenFile with no sender"))?;
    let parsed = match parse_open_file(call) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!(
                "td-portal: refused FileChooser OpenFile: {}: {}",
                error.name, error.text
            );
            if wants_reply {
                let reply_serial = connection.next_serial()?;
                let frame = method_error(
                    call.endian,
                    reply_serial,
                    call.serial,
                    owner,
                    error.name,
                    error.text,
                )?;
                connection.write_frame(&frame)?;
            }
            return Ok(());
        }
    };
    if state.pending.len() >= MAX_PENDING_OPENS
        || pending_open_count_for_owner(state, owner) >= MAX_PENDING_OPENS_PER_OWNER
    {
        if wants_reply {
            let reply_serial = connection.next_serial()?;
            let frame = method_error(
                call.endian,
                reply_serial,
                call.serial,
                owner,
                "org.freedesktop.DBus.Error.LimitsExceeded",
                "too many FileChooser caller identities are pending",
            )?;
            connection.write_frame(&frame)?;
        }
        return Ok(());
    }
    let query_serial = connection.next_serial()?;
    let query = credentials_query(query_serial, owner)?;
    state.pending.insert(
        query_serial,
        PendingOpen {
            endian: call.endian,
            call_serial: call.serial,
            owner: owner.to_string(),
            wants_reply,
            token: parsed.token,
            title: parsed.title,
            parent_handle: parsed.parent_handle,
            mode: parsed.mode,
            accept_label: parsed.accept_label,
            filter: parsed.filter,
            descriptors: parsed.descriptors,
        },
    );
    connection.write_frame(&query)
}

fn pending_identity_count(state: &ServiceState) -> usize {
    state
        .pending
        .len()
        .saturating_add(state.pending_audits.len())
}

fn pending_identity_count_for_owner(state: &ServiceState, owner: &str) -> usize {
    pending_open_count_for_owner(state, owner).saturating_add(
        state
            .pending_audits
            .values()
            .filter_map(|path| state.active.get(path))
            .filter(|active| active.owner == owner)
            .count(),
    )
}

fn pending_open_count_for_owner(state: &ServiceState, owner: &str) -> usize {
    state
        .pending
        .values()
        .filter(|pending| pending.owner == owner)
        .count()
}

fn credentials_query(serial: u32, owner: &str) -> io::Result<Vec<u8>> {
    message::Builder::method_call(
        Endian::Little,
        BUS_PATH,
        Some(BUS_NAME),
        "GetConnectionCredentials",
    )
    .destination(BUS_NAME)
    .serial(serial)
    .body("s", |writer| writer.string(owner))
    .map_err(wire_error)?
    .encode()
    .map_err(message_error)
}

fn begin_active_audit(connection: &mut Connection, state: &mut ServiceState) -> io::Result<()> {
    if !state.pending_audits.is_empty() {
        return Ok(());
    }
    let Some((path, active)) = state.active.iter().find(|(_, active)| !active.cancelled) else {
        return Ok(());
    };
    let path = path.clone();
    let owner = active.owner.clone();
    if pending_identity_count(state) >= MAX_PENDING_IDENTITIES
        || pending_identity_count_for_owner(state, &owner) >= MAX_PENDING_IDENTITIES_PER_OWNER
    {
        return Ok(());
    }
    let serial = connection.next_serial()?;
    let query = credentials_query(serial, &owner)?;
    state.pending_audits.insert(serial, path);
    connection.write_frame(&query)
}

fn consume_active_audit_reply(
    connection: &mut Connection,
    state: &mut ServiceState,
    reply: &Message<'_>,
) -> io::Result<bool> {
    let Some(reply_serial) = reply.fields.reply_serial else {
        return Ok(false);
    };
    if !state.pending_audits.contains_key(&reply_serial) {
        return Ok(false);
    }
    if !matches!(reply.kind, MessageType::MethodReturn | MessageType::Error)
        || reply.fields.sender != Some(BUS_NAME)
        || reply.fields.destination != connection.unique.as_deref()
    {
        return Ok(true);
    }
    let path = state
        .pending_audits
        .remove(&reply_serial)
        .ok_or_else(|| io::Error::other("an active FileChooser audit disappeared"))?;
    // The pairs `consume_identity_reply` admits.
    let admitted = match state.active.get(&path) {
        Some(active) if active.descriptors => "web",
        _ => "firefox",
    };
    let live = reply.kind == MessageType::MethodReturn
        && credentials_app_id(reply, state.application_policy.as_ref())
            .is_ok_and(|app_id| app_id.as_deref() == Some(admitted));
    if live {
        return Ok(true);
    }
    let response = state
        .active
        .get(&path)
        .filter(|active| !active.cancelled)
        .map(|active| (active.endian, active.owner.clone()));
    if state.handles.retire(&path) {
        eprintln!("td-portal: FileChooser {path} lost its authenticated owner");
        if let Some((endian, owner)) = response {
            let outcome = Err("FileChooser lost its authenticated owner".to_string());
            let serial = connection.next_serial()?;
            let frame = file_chooser_response(endian, serial, &path, &owner, &outcome, None)?;
            connection.write_frame(&frame)?;
        }
    }
    cancel_dialog(state, &path)?;
    Ok(true)
}

fn consume_identity_reply(
    connection: &mut Connection,
    state: &mut ServiceState,
    events: &mpsc::SyncSender<ServiceEvent>,
    reply: &Message<'_>,
) -> io::Result<bool> {
    let Some(reply_serial) = reply.fields.reply_serial else {
        return Ok(false);
    };
    if !state.pending.contains_key(&reply_serial) {
        return Ok(false);
    }
    if !matches!(reply.kind, MessageType::MethodReturn | MessageType::Error)
        || reply.fields.sender != Some(BUS_NAME)
        || reply.fields.destination != connection.unique.as_deref()
    {
        return Ok(true);
    }
    let pending = state
        .pending
        .remove(&reply_serial)
        .ok_or_else(|| io::Error::other("a pending FileChooser identity disappeared"))?;
    if reply.kind == MessageType::Error {
        return refuse_open_file_identity(
            connection,
            &pending,
            "the broker refused caller identity",
        )
        .map(|()| true);
    }
    let app_id = match credentials_app_id(reply, state.application_policy.as_ref()) {
        Ok(app_id) => app_id,
        Err(error) => {
            eprintln!("td-portal: refused malformed FileChooser identity: {error}");
            return refuse_open_file_identity(
                connection,
                &pending,
                "the broker returned an invalid caller identity",
            )
            .map(|()| true);
        }
    };
    // Firefox chooses in its Downloads grant and takes URIs; td-web
    // chooses in the person's home view and takes descriptors alone.
    let (roots, unavailable) = match (app_id.as_deref(), pending.descriptors) {
        (Some("firefox"), false) => (
            (
                PathBuf::from(&state.roots.downloads.0),
                PathBuf::from(&state.roots.downloads.1),
            ),
            "FileChooser Downloads grant is unavailable",
        ),
        (Some("web"), true) => (
            (
                PathBuf::from(&state.roots.home),
                PathBuf::from(&state.roots.home),
            ),
            "FileChooser home view is unavailable",
        ),
        _ => {
            return refuse_open_file_identity(
                connection,
                &pending,
                "FileChooser admits only the authenticated Firefox grant and td-web's descriptors",
            )
            .map(|()| true);
        }
    };
    if state.active.len() >= MAX_ACTIVE_FILE_CHOOSERS {
        return refuse_open_file_limit(connection, &pending).map(|()| true);
    }
    if !download_grant_ready(&roots.0, PORTAL_UID) {
        return refuse_open_file_identity(connection, &pending, unavailable).map(|()| true);
    }
    let path = match state
        .handles
        .reserve(HandleKind::Request, &pending.owner, &pending.token)
    {
        Ok(path) => path,
        Err(error) => {
            return refuse_open_file_reservation(connection, &pending, error).map(|()| true)
        }
    };
    if pending.wants_reply {
        let serial = connection.next_serial()?;
        let frame = method_return(
            pending.endian,
            serial,
            pending.call_serial,
            &pending.owner,
            "o",
            |writer| writer.object_path(&path),
        )?;
        connection.write_frame(&frame)?;
    }
    state.active.insert(
        path.clone(),
        ActiveDialog {
            owner: pending.owner.clone(),
            endian: pending.endian,
            cancel: None,
            presented: false,
            cancelled: false,
            filter: pending.filter.clone(),
            descriptors: pending.descriptors,
        },
    );
    let config = dialog::DialogConfig {
        socket: PathBuf::from(FILE_CHOOSER_SOCKET),
        runtime_directory: PathBuf::from(FILE_CHOOSER_RUNTIME),
        title: pending.title,
        parent_handle: pending.parent_handle,
        app_id: app_id.unwrap_or_default(),
        host_root: roots.0,
        guest_root: roots.1,
        mode: pending.mode,
        accept_label: pending.accept_label,
        filter: pending.filter,
        hide_dots: pending.descriptors,
        connector: state.connector.clone(),
        typeface: state.typeface.clone(),
    };
    let event_sender = events.clone();
    let event_path = path.clone();
    if let Err(error) = dialog::spawn(config, move |notice| {
        event_sender
            .send(ServiceEvent::Dialog {
                path: event_path.clone(),
                notice,
            })
            .map_err(|_| "portal service stopped before its dialog worker".to_string())
    }) {
        state.active.remove(&path);
        if !state.handles.retire(&path) {
            return Err(io::Error::other(
                "failed FileChooser worker lost its Request handle",
            ));
        }
        let serial = connection.next_serial()?;
        connection.write_frame(&file_chooser_response(
            pending.endian,
            serial,
            &path,
            &pending.owner,
            &Err(error),
            None,
        )?)?;
    }
    Ok(true)
}

fn consume_dialog_notice(
    connection: &mut Connection,
    state: &mut ServiceState,
    path: &str,
    notice: dialog::Notice,
) -> io::Result<()> {
    match notice {
        dialog::Notice::Connected(stream) => {
            if let Some(active) = state.active.get_mut(path) {
                if active.cancelled {
                    shutdown_dialog_stream(&stream)?;
                    return Ok(());
                }
                if active.cancel.replace(stream).is_some() {
                    return Err(io::Error::other(
                        "a FileChooser worker sent two cancellation handles",
                    ));
                }
            } else {
                shutdown_dialog_stream(&stream)?;
            }
        }
        dialog::Notice::Presented {
            width,
            height,
            checksum,
        } => {
            let Some(active) = state.active.get_mut(path) else {
                return Ok(());
            };
            if active.cancelled {
                return Ok(());
            }
            if active.presented {
                return Err(io::Error::other(
                    "a FileChooser worker announced its first frame twice",
                ));
            }
            active.presented = true;
            println!(
                "TD-PORTAL-FILE-CHOOSER-PRESENTED path={path} size={width}x{height} checksum={checksum:016x}"
            );
            io::stdout().flush()?;
        }
        dialog::Notice::Completed(outcome) => {
            let Some(active) = state.active.remove(path) else {
                return Ok(());
            };
            state
                .pending_audits
                .retain(|_, audited_path| audited_path != path);
            if active.cancelled {
                return Ok(());
            }
            let outcome = require_presented_outcome(active.presented, outcome);
            if !state.handles.retire(path) {
                return Err(io::Error::other(
                    "a completed FileChooser lost its Request handle",
                ));
            }
            if active.descriptors {
                return deliver_chosen(connection, path, &active, outcome, &state.roots.home);
            }
            let serial = connection.next_serial()?;
            let (frame, record) = file_chooser_completion(
                active.endian,
                serial,
                path,
                &active.owner,
                &outcome,
                active.filter.as_ref(),
            )?;
            connection.write_frame(&frame)?;
            println!("{record}");
            io::stdout().flush()?;
        }
    }
    Ok(())
}

fn require_presented_outcome(
    presented: bool,
    outcome: Result<file_chooser::Outcome, String>,
) -> Result<file_chooser::Outcome, String> {
    if !presented && outcome.is_ok() {
        Err("FileChooser completed before a presented modal frame".into())
    } else {
        outcome
    }
}

fn cancel_dialog(state: &mut ServiceState, path: &str) -> io::Result<()> {
    state
        .pending_audits
        .retain(|_, audited_path| audited_path != path);
    let Some(active) = state.active.get_mut(path) else {
        return Ok(());
    };
    if active.cancelled {
        return Ok(());
    }
    active.cancelled = true;
    if let Some(stream) = active.cancel.take() {
        shutdown_dialog_stream(&stream)?;
    } else {
        eprintln!(
            "FileChooser {path} was cancelled before its blocking AF_UNIX connect returned; retaining the sole dialog slot"
        );
    }
    Ok(())
}

fn shutdown_dialog_stream(stream: &UnixStream) -> io::Result<()> {
    match stream.shutdown(Shutdown::Both) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotConnected => Ok(()),
        Err(error) => Err(error),
    }
}

#[derive(Debug, Default)]
struct Outbound {
    frames: Vec<Vec<u8>>,
    retire: Option<String>,
}

impl Outbound {
    fn reply(wants_reply: bool, frame: Vec<u8>) -> Self {
        let mut frames = Vec::with_capacity(1);
        if wants_reply {
            frames.push(frame);
        }
        Self {
            frames,
            retire: None,
        }
    }
}

fn dispatch(
    call: &Message<'_>,
    settings: &Settings,
    handles: &mut Handles,
    serials: &mut u32,
) -> io::Result<Outbound> {
    if call.kind == MessageType::Signal {
        consume_owner_departure(call, handles)?;
        return Ok(Outbound::default());
    }
    if call.kind != MessageType::MethodCall {
        return Ok(Outbound::default());
    }
    let wants_reply = call.flags & message::FLAG_NO_REPLY_EXPECTED == 0;
    let sender = call
        .fields
        .sender
        .ok_or_else(|| io::Error::other("the broker forwarded a call with no sender"))?;
    if let (Some(path), Some(interface), Some("Close")) =
        (call.fields.path, call.fields.interface, call.fields.member)
    {
        if matches!(
            interface,
            handles::REQUEST_INTERFACE | handles::SESSION_INTERFACE
        ) {
            return close_handle(call, handles, serials, sender, path, interface, wants_reply);
        }
    }
    let serial = next_serial_value(serials)?;
    let answer = match (call.fields.path, call.fields.interface, call.fields.member) {
        (Some(PORTAL_PATH), Some(SETTINGS_INTERFACE), Some("ReadAll")) => {
            read_all_reply(call, settings, serial, sender)
        }
        (Some(PORTAL_PATH), Some(SETTINGS_INTERFACE), Some("Read")) => {
            read_reply(call, settings, serial, sender)
        }
        (Some(PORTAL_PATH), Some(BACKGROUND_INTERFACE), Some("RequestBackground")) => {
            return request_background(call, handles, serials, serial, sender, wants_reply)
        }
        (Some(PORTAL_PATH), Some(FILE_CHOOSER_INTERFACE), Some("SaveFile" | "SaveFiles")) => {
            if exact_signature(call, "ssa{sv}") {
                method_error(
                    call.endian,
                    serial,
                    call.serial,
                    sender,
                    UNSUPPORTED_OPEN,
                    "td FileChooser does not yet implement saving",
                )
            } else {
                invalid_args(
                    call,
                    serial,
                    sender,
                    "SaveFile and SaveFiles take parent, title, and options",
                )
            }
        }
        (Some(PORTAL_PATH), Some(PROPERTIES_INTERFACE), Some("Get")) => {
            property_get_reply(call, serial, sender)
        }
        (Some(PORTAL_PATH), Some(PROPERTIES_INTERFACE), Some("GetAll")) => {
            property_get_all_reply(call, serial, sender)
        }
        (Some(PORTAL_PATH), Some(PROPERTIES_INTERFACE), Some("Set")) => {
            property_set_reply(call, serial, sender)
        }
        (Some(path), Some(PROPERTIES_INTERFACE), Some("Get")) => {
            handle_property_get(call, handles, serial, sender, path)
        }
        (Some(path), Some(PROPERTIES_INTERFACE), Some("GetAll")) => {
            handle_property_get_all(call, handles, serial, sender, path)
        }
        (Some(path), Some(PROPERTIES_INTERFACE), Some("Set")) => {
            handle_property_set(call, handles, serial, sender, path)
        }
        (Some(PORTAL_PATH), Some(INTROSPECT_INTERFACE), Some("Introspect")) => {
            if exact_signature(call, "") {
                method_return(call.endian, serial, call.serial, sender, "s", |writer| {
                    writer.string(INTROSPECTION_XML)
                })
            } else {
                invalid_args(call, serial, sender, "Introspect takes no arguments")
            }
        }
        (Some(path), Some(INTROSPECT_INTERFACE), Some("Introspect")) => {
            introspect_handle(call, handles, serial, sender, path)
        }
        (_, Some(PEER_INTERFACE), Some("Ping")) => {
            if exact_signature(call, "") {
                method_return(call.endian, serial, call.serial, sender, "", |_| Ok(()))
            } else {
                invalid_args(call, serial, sender, "Ping takes no arguments")
            }
        }
        _ => method_error(
            call.endian,
            serial,
            call.serial,
            sender,
            UNKNOWN_METHOD_ERROR,
            UNKNOWN_METHOD_TEXT,
        ),
    }?;
    Ok(Outbound::reply(wants_reply, answer))
}

fn consume_owner_departure(call: &Message<'_>, handles: &mut Handles) -> io::Result<()> {
    if let Some(owner) = owner_departure(call)? {
        handles.remove_owner(owner);
    }
    Ok(())
}

/// Whether `call` is the broker saying a well-known name has a new owner.
fn name_acquired(call: &Message<'_>) -> bool {
    let from_broker = call.fields.sender == Some(BUS_NAME)
        && call.fields.path == Some(BUS_PATH)
        && call.fields.interface == Some(BUS_NAME)
        && call.fields.member == Some("NameOwnerChanged");
    from_broker
        && matches!(
            call.args(),
            [Value::Str(name), Value::Str(_), Value::Str(new)]
                if !new.is_empty() && !name.starts_with(':')
        )
}
fn owner_departure<'a>(call: &'a Message<'a>) -> io::Result<Option<&'a str>> {
    if call.fields.sender != Some(BUS_NAME)
        || call.fields.path != Some(BUS_PATH)
        || call.fields.interface != Some(BUS_NAME)
        || call.fields.member != Some("NameOwnerChanged")
    {
        return Ok(None);
    }
    if !exact_signature(call, "sss") {
        return Err(io::Error::other(
            "the broker sent a malformed NameOwnerChanged signal",
        ));
    }
    let [Value::Str(name), Value::Str(old), Value::Str(new)] = call.args() else {
        return Err(io::Error::other(
            "the broker sent a malformed NameOwnerChanged body",
        ));
    };
    if new.is_empty() && name == old && name::valid_unique_name(name) {
        return Ok(Some(name));
    }
    Ok(None)
}

fn introspect_handle(
    call: &Message<'_>,
    handles: &Handles,
    serial: u32,
    sender: &str,
    path: &str,
) -> io::Result<Vec<u8>> {
    if !exact_signature(call, "") {
        return invalid_args(call, serial, sender, "Introspect takes no arguments");
    }
    let xml = match handles.lookup(path, sender) {
        Ok(HandleKind::Request) => REQUEST_INTROSPECTION_XML,
        Ok(HandleKind::Session) => SESSION_INTROSPECTION_XML,
        Err(LookupError::Missing | LookupError::Foreign) => {
            return unknown_object(call, serial, sender, "that portal handle does not exist")
        }
    };
    method_return(call.endian, serial, call.serial, sender, "s", |writer| {
        writer.string(xml)
    })
}

fn handle_property_get(
    call: &Message<'_>,
    handles: &Handles,
    serial: u32,
    sender: &str,
    path: &str,
) -> io::Result<Vec<u8>> {
    let Some((interface, property)) = two_strings(call) else {
        return invalid_args(
            call,
            serial,
            sender,
            "Get takes interface and property strings",
        );
    };
    let kind = match handle_kind(call, handles, serial, sender, path)? {
        Ok(kind) => kind,
        Err(frame) => return Ok(frame),
    };
    if !known_handle_interface(kind, interface) {
        return unknown_interface(call, serial, sender);
    }
    if kind != HandleKind::Session
        || property != "version"
        || !matches!(interface, "" | handles::SESSION_INTERFACE)
    {
        return unknown_property(call, serial, sender);
    }
    method_return(call.endian, serial, call.serial, sender, "v", |writer| {
        writer.variant("u", |writer| {
            writer.uint32(SESSION_VERSION);
            Ok(())
        })
    })
}

fn handle_property_get_all(
    call: &Message<'_>,
    handles: &Handles,
    serial: u32,
    sender: &str,
    path: &str,
) -> io::Result<Vec<u8>> {
    if !exact_signature(call, "s") {
        return invalid_args(call, serial, sender, "GetAll takes one interface string");
    }
    let Some(interface) = call.args().first().and_then(Value::as_str) else {
        return invalid_args(call, serial, sender, "GetAll takes one interface string");
    };
    let kind = match handle_kind(call, handles, serial, sender, path)? {
        Ok(kind) => kind,
        Err(frame) => return Ok(frame),
    };
    if !known_handle_interface(kind, interface) {
        return unknown_interface(call, serial, sender);
    }
    method_return(
        call.endian,
        serial,
        call.serial,
        sender,
        "a{sv}",
        |writer| {
            writer.array("{sv}", |writer| {
                if kind == HandleKind::Session
                    && matches!(interface, "" | handles::SESSION_INTERFACE)
                {
                    writer.dict_entry(|writer| {
                        writer.string("version")?;
                        writer.variant("u", |writer| {
                            writer.uint32(SESSION_VERSION);
                            Ok(())
                        })
                    })?;
                }
                Ok(())
            })
        },
    )
}

fn handle_property_set(
    call: &Message<'_>,
    handles: &Handles,
    serial: u32,
    sender: &str,
    path: &str,
) -> io::Result<Vec<u8>> {
    if !exact_signature(call, "ssv") {
        return invalid_args(
            call,
            serial,
            sender,
            "Set takes interface, property, and variant arguments",
        );
    }
    let [Value::Str(interface), Value::Str(property), Value::Variant(_)] = call.args() else {
        return invalid_args(
            call,
            serial,
            sender,
            "Set takes interface, property, and variant arguments",
        );
    };
    let kind = match handle_kind(call, handles, serial, sender, path)? {
        Ok(kind) => kind,
        Err(frame) => return Ok(frame),
    };
    if !known_handle_interface(kind, interface) {
        return unknown_interface(call, serial, sender);
    }
    if kind != HandleKind::Session
        || *property != "version"
        || !matches!(*interface, "" | handles::SESSION_INTERFACE)
    {
        return unknown_property(call, serial, sender);
    }
    method_error(
        call.endian,
        serial,
        call.serial,
        sender,
        "org.freedesktop.DBus.Error.PropertyReadOnly",
        "the Session version is read-only",
    )
}

fn handle_kind(
    call: &Message<'_>,
    handles: &Handles,
    serial: u32,
    sender: &str,
    path: &str,
) -> io::Result<Result<HandleKind, Vec<u8>>> {
    Ok(match handles.lookup(path, sender) {
        Ok(kind) => Ok(kind),
        Err(LookupError::Missing) => Err(unknown_object(
            call,
            serial,
            sender,
            "that portal handle does not exist",
        )?),
        Err(LookupError::Foreign) => Err(unknown_object(
            call,
            serial,
            sender,
            "that portal handle does not exist",
        )?),
    })
}

fn handle_interface(kind: HandleKind) -> &'static str {
    match kind {
        HandleKind::Request => handles::REQUEST_INTERFACE,
        HandleKind::Session => handles::SESSION_INTERFACE,
    }
}

fn known_handle_interface(kind: HandleKind, interface: &str) -> bool {
    interface.is_empty()
        || interface == handle_interface(kind)
        || matches!(
            interface,
            PROPERTIES_INTERFACE | INTROSPECT_INTERFACE | PEER_INTERFACE
        )
}

fn close_handle(
    call: &Message<'_>,
    handles: &Handles,
    serials: &mut u32,
    sender: &str,
    path: &str,
    interface: &str,
    wants_reply: bool,
) -> io::Result<Outbound> {
    let serial = next_serial_value(serials)?;
    if !exact_signature(call, "") {
        return invalid_args(call, serial, sender, "Close takes no arguments")
            .map(|frame| Outbound::reply(wants_reply, frame));
    }
    let expected = if interface == handles::REQUEST_INTERFACE {
        HandleKind::Request
    } else {
        HandleKind::Session
    };
    let kind = match handles.lookup(path, sender) {
        Ok(kind) => kind,
        Err(LookupError::Missing | LookupError::Foreign) => {
            return unknown_object(call, serial, sender, "that portal handle does not exist")
                .map(|frame| Outbound::reply(wants_reply, frame))
        }
    };
    if kind != expected {
        return unknown_interface(call, serial, sender)
            .map(|frame| Outbound::reply(wants_reply, frame));
    }
    let mut frames = Vec::with_capacity(2);
    if wants_reply {
        frames.push(method_return(
            call.endian,
            serial,
            call.serial,
            sender,
            "",
            |_| Ok(()),
        )?);
    }
    Ok(Outbound {
        frames,
        retire: Some(path.to_string()),
    })
}

fn exact_signature(call: &Message<'_>, signature: &str) -> bool {
    call.fields.signature.unwrap_or("") == signature
}

#[derive(Debug)]
struct ParsedOpen {
    token: String,
    title: String,
    parent_handle: String,
    mode: file_chooser::Mode,
    accept_label: Option<String>,
    filter: Option<file_chooser::FileFilter>,
    descriptors: bool,
}

#[derive(Clone, Copy, Debug)]
struct PortalCallError {
    name: &'static str,
    text: &'static str,
}

const INVALID_OPEN: &str = "org.freedesktop.DBus.Error.InvalidArgs";
const UNSUPPORTED_OPEN: &str = "org.freedesktop.portal.Error.NotSupported";

fn open_error(name: &'static str, text: &'static str) -> PortalCallError {
    PortalCallError { name, text }
}

fn parse_open_file(call: &Message<'_>) -> Result<ParsedOpen, PortalCallError> {
    if !exact_signature(call, "ssa{sv}") {
        return Err(open_error(
            INVALID_OPEN,
            "OpenFile takes parent, title, and options",
        ));
    }
    let [Value::Str(parent), Value::Str(title), Value::Array(options)] = call.args() else {
        return Err(open_error(
            INVALID_OPEN,
            "OpenFile arguments have the wrong shape",
        ));
    };
    if title.len() > MAX_FILE_CHOOSER_TITLE_BYTES || title.chars().any(char::is_control) {
        return Err(open_error(
            INVALID_OPEN,
            "OpenFile title is outside the 256-byte text bound",
        ));
    }
    let parent_handle = if parent.is_empty() {
        String::new()
    } else if let Some(handle) = parent.strip_prefix("wayland:") {
        if handle.is_empty()
            || handle.len() > 128
            || handle.bytes().any(|byte| !byte.is_ascii_graphic())
        {
            return Err(open_error(
                INVALID_OPEN,
                "OpenFile has a malformed Wayland parent handle",
            ));
        }
        handle.to_string()
    } else {
        return Err(open_error(
            UNSUPPORTED_OPEN,
            "td FileChooser supports only Wayland parent identifiers",
        ));
    };
    let entries = options
        .values(MAX_PORTAL_OPTIONS)
        .map_err(|_| open_error(INVALID_OPEN, "OpenFile has too many options"))?;
    let mut token = None;
    let mut multiple = None;
    let mut directory = None;
    let mut modal = None;
    let mut accept_label = None;
    let mut filters = None;
    let mut current_filter = None;
    let mut current_folder = false;
    let mut descriptors = None;
    for entry in entries {
        let pair = entry
            .as_seq()
            .ok_or_else(|| open_error(INVALID_OPEN, "an OpenFile option is not an entry"))?
            .values(2)
            .map_err(|_| open_error(INVALID_OPEN, "an OpenFile option is malformed"))?;
        let [Value::Str(key), Value::Variant(value)] = pair.as_slice() else {
            return Err(open_error(
                INVALID_OPEN,
                "an OpenFile option has the wrong shape",
            ));
        };
        match *key {
            "handle_token" => {
                if token.is_some() {
                    return Err(open_error(INVALID_OPEN, "handle_token appears twice"));
                }
                let text = variant_string(*value, "handle_token")?;
                if !handles::valid_token(text) {
                    return Err(open_error(
                        INVALID_OPEN,
                        "handle_token is not a valid object-path element",
                    ));
                }
                token = Some(text.to_string());
            }
            "multiple" => {
                if multiple
                    .replace(variant_bool(*value, "multiple")?)
                    .is_some()
                {
                    return Err(open_error(INVALID_OPEN, "multiple appears twice"));
                }
            }
            "directory" => {
                if directory
                    .replace(variant_bool(*value, "directory")?)
                    .is_some()
                {
                    return Err(open_error(INVALID_OPEN, "directory appears twice"));
                }
            }
            "modal" => {
                if modal.replace(variant_bool(*value, "modal")?).is_some() {
                    return Err(open_error(INVALID_OPEN, "modal appears twice"));
                }
            }
            "accept_label" => {
                if accept_label.is_some() {
                    return Err(open_error(INVALID_OPEN, "accept_label appears twice"));
                }
                let label = variant_string(*value, "accept_label")?;
                if label.is_empty()
                    || label.len() > file_chooser::MAX_ACCEPT_LABEL_BYTES
                    || label.chars().any(char::is_control)
                {
                    return Err(open_error(
                        INVALID_OPEN,
                        "accept_label is outside the 64-byte text bound",
                    ));
                }
                accept_label = Some(label.to_string());
            }
            "filters" => {
                if filters.is_some() {
                    return Err(open_error(INVALID_OPEN, "filters appears twice"));
                }
                filters = Some(parse_filters(*value)?);
            }
            "current_filter" => {
                if current_filter.is_some() {
                    return Err(open_error(INVALID_OPEN, "current_filter appears twice"));
                }
                current_filter = Some(parse_current_filter(*value)?);
            }
            "current_folder" => {
                if current_folder {
                    return Err(open_error(INVALID_OPEN, "current_folder appears twice"));
                }
                current_folder = true;
                validate_current_folder(*value)?;
            }
            "choices" => {
                return Err(open_error(
                    UNSUPPORTED_OPEN,
                    "td FileChooser does not yet implement choices",
                ));
            }
            // td's own: the files as read-only descriptors, one a
            // message, rather than URIs (applications/portals.md, "Caller
            // authentication").
            "td.descriptors" => {
                if descriptors.is_some() {
                    return Err(open_error(INVALID_OPEN, "td.descriptors appears twice"));
                }
                descriptors = Some(variant_bool(*value, "td.descriptors")?);
            }
            _ => {}
        }
    }
    let filter = select_filter(filters, current_filter)?;
    let descriptors = descriptors.unwrap_or(false);
    if descriptors && directory == Some(true) {
        return Err(open_error(
            UNSUPPORTED_OPEN,
            "td FileChooser hands a directory to no caller as a descriptor",
        ));
    }
    if modal == Some(false) {
        return Err(open_error(
            UNSUPPORTED_OPEN,
            "td FileChooser currently serves modal requests only",
        ));
    }
    let multiple = multiple.unwrap_or(false);
    let directory = directory.unwrap_or(false);
    if multiple && directory {
        return Err(open_error(
            UNSUPPORTED_OPEN,
            "td FileChooser does not yet select multiple directories",
        ));
    }
    Ok(ParsedOpen {
        token: token.unwrap_or_else(|| format!("td_{}", call.serial)),
        title: title.to_string(),
        parent_handle,
        mode: if directory {
            file_chooser::Mode::OpenDirectory
        } else {
            file_chooser::Mode::OpenFile { multiple }
        },
        accept_label,
        filter,
        descriptors,
    })
}

fn variant_string<'a>(
    value: wire::Seq<'a>,
    option: &'static str,
) -> Result<&'a str, PortalCallError> {
    if value.signature() != "s" {
        return Err(open_error(
            INVALID_OPEN,
            "an OpenFile string option is mistyped",
        ));
    }
    let values = value
        .values(1)
        .map_err(|_| open_error(INVALID_OPEN, "an OpenFile string option is malformed"))?;
    match values.as_slice() {
        [Value::Str(text)] => Ok(*text),
        _ => Err(open_error(INVALID_OPEN, option)),
    }
}

fn variant_bool(value: wire::Seq<'_>, option: &'static str) -> Result<bool, PortalCallError> {
    if value.signature() != "b" {
        return Err(open_error(
            INVALID_OPEN,
            "an OpenFile boolean option is mistyped",
        ));
    }
    let values = value
        .values(1)
        .map_err(|_| open_error(INVALID_OPEN, "an OpenFile boolean option is malformed"))?;
    match values.as_slice() {
        [Value::Bool(value)] => Ok(*value),
        _ => Err(open_error(INVALID_OPEN, option)),
    }
}

#[derive(Debug, Eq, PartialEq)]
struct ParsedFileFilter {
    label: String,
    rules: Vec<(u32, String)>,
}

impl ParsedFileFilter {
    fn selected_all_files(&self) -> Result<file_chooser::FileFilter, PortalCallError> {
        let [(kind, pattern)] = self.rules.as_slice() else {
            return Err(open_error(
                UNSUPPORTED_OPEN,
                "td FileChooser supports an all-files current filter",
            ));
        };
        if *kind != 0 || !matches!(pattern.as_str(), "*" | "*.*") {
            return Err(open_error(
                UNSUPPORTED_OPEN,
                "td FileChooser supports an all-files current filter",
            ));
        }
        file_chooser::FileFilter::all_files(&self.label, pattern)
            .map_err(|_| open_error(INVALID_OPEN, "the all-files filter is malformed"))
    }
}

fn parse_filters(value: wire::Seq<'_>) -> Result<Vec<ParsedFileFilter>, PortalCallError> {
    if value.signature() != "a(sa(us))" {
        return Err(open_error(INVALID_OPEN, "filters has the wrong type"));
    }
    let values = value
        .values(1)
        .map_err(|_| open_error(INVALID_OPEN, "filters is malformed"))?;
    let Some(Value::Array(filters)) = values.first() else {
        return Err(open_error(INVALID_OPEN, "filters has the wrong shape"));
    };
    let filters = filters
        .values(32)
        .map_err(|_| open_error(INVALID_OPEN, "filters exceeds 32 entries"))?;
    let mut parsed = Vec::with_capacity(filters.len());
    for filter in filters {
        parsed.push(parse_filter(filter)?);
    }
    Ok(parsed)
}

fn parse_current_filter(value: wire::Seq<'_>) -> Result<ParsedFileFilter, PortalCallError> {
    if value.signature() != "(sa(us))" {
        return Err(open_error(
            INVALID_OPEN,
            "current_filter has the wrong type",
        ));
    }
    let values = value
        .values(1)
        .map_err(|_| open_error(INVALID_OPEN, "current_filter is malformed"))?;
    let Some(filter) = values.first().copied() else {
        return Err(open_error(INVALID_OPEN, "current_filter is empty"));
    };
    parse_filter(filter)
}

fn parse_filter(filter: Value<'_>) -> Result<ParsedFileFilter, PortalCallError> {
    let fields = filter
        .as_seq()
        .ok_or_else(|| open_error(INVALID_OPEN, "a file filter is not a structure"))?
        .values(2)
        .map_err(|_| open_error(INVALID_OPEN, "a file filter is malformed"))?;
    let [Value::Str(label), Value::Array(rules)] = fields.as_slice() else {
        return Err(open_error(
            INVALID_OPEN,
            "a file filter has the wrong shape",
        ));
    };
    if label.is_empty() || label.len() > 256 || label.chars().any(char::is_control) {
        return Err(open_error(
            INVALID_OPEN,
            "a file filter label is outside the 256-byte text bound",
        ));
    }
    let rules = rules
        .values(32)
        .map_err(|_| open_error(INVALID_OPEN, "a file filter exceeds 32 rules"))?;
    let mut parsed_rules = Vec::with_capacity(rules.len());
    for rule in rules {
        let pair = rule
            .as_seq()
            .ok_or_else(|| open_error(INVALID_OPEN, "a file filter rule is not a structure"))?
            .values(2)
            .map_err(|_| open_error(INVALID_OPEN, "a file filter rule is malformed"))?;
        let [Value::Uint32(kind), Value::Str(pattern)] = pair.as_slice() else {
            return Err(open_error(
                INVALID_OPEN,
                "a file filter rule has the wrong shape",
            ));
        };
        if !matches!(*kind, 0 | 1)
            || pattern.is_empty()
            || pattern.len() > 256
            || pattern.chars().any(char::is_control)
        {
            return Err(open_error(
                INVALID_OPEN,
                "a file filter rule is outside its closed bound",
            ));
        }
        parsed_rules.push((*kind, (*pattern).to_string()));
    }
    Ok(ParsedFileFilter {
        label: (*label).to_string(),
        rules: parsed_rules,
    })
}

fn select_filter(
    filters: Option<Vec<ParsedFileFilter>>,
    current: Option<ParsedFileFilter>,
) -> Result<Option<file_chooser::FileFilter>, PortalCallError> {
    let filters = filters.unwrap_or_default();
    if filters.is_empty() {
        return if current.is_some() {
            Err(open_error(
                UNSUPPORTED_OPEN,
                "current_filter requires a matching filters entry",
            ))
        } else {
            Ok(None)
        };
    }
    let selected = match current {
        Some(current) => {
            if !filters.iter().any(|filter| filter == &current) {
                return Err(open_error(
                    UNSUPPORTED_OPEN,
                    "current_filter does not select an advertised filter",
                ));
            }
            current
        }
        None if filters.len() == 1 => filters
            .into_iter()
            .next()
            .ok_or_else(|| open_error(INVALID_OPEN, "the file filter list disappeared"))?,
        None => {
            return Err(open_error(
                UNSUPPORTED_OPEN,
                "multiple filters require an explicit current_filter",
            ));
        }
    };
    selected.selected_all_files().map(Some)
}

fn validate_current_folder(value: wire::Seq<'_>) -> Result<(), PortalCallError> {
    if value.signature() != "ay" {
        return Err(open_error(
            INVALID_OPEN,
            "current_folder has the wrong type",
        ));
    }
    let values = value
        .values(1)
        .map_err(|_| open_error(INVALID_OPEN, "current_folder is malformed"))?;
    let Some(Value::Array(bytes)) = values.first() else {
        return Err(open_error(
            INVALID_OPEN,
            "current_folder has the wrong shape",
        ));
    };
    let bytes = bytes
        .as_bytes()
        .ok_or_else(|| open_error(INVALID_OPEN, "current_folder is not bytes"))?;
    if bytes.len() > file_chooser::MAX_PATH_BYTES.saturating_add(1)
        || bytes.last().copied() != Some(0)
        || bytes
            .get(..bytes.len().saturating_sub(1))
            .is_some_and(|path| path.contains(&0))
    {
        return Err(open_error(
            INVALID_OPEN,
            "current_folder is not one bounded NUL-terminated path",
        ));
    }
    Ok(())
}

fn two_strings<'a>(call: &'a Message<'a>) -> Option<(&'a str, &'a str)> {
    if !exact_signature(call, "ss") {
        return None;
    }
    match call.args() {
        [Value::Str(first), Value::Str(second)] => Some((first, second)),
        _ => None,
    }
}

fn request_background(
    call: &Message<'_>,
    handles: &mut Handles,
    serials: &mut u32,
    reply_serial: u32,
    sender: &str,
    wants_reply: bool,
) -> io::Result<Outbound> {
    let token = match background_token(call) {
        Ok(Some(token)) => token.to_string(),
        Ok(None) => format!("td_{}", call.serial),
        Err(text) => {
            return invalid_args(call, reply_serial, sender, text)
                .map(|frame| Outbound::reply(wants_reply, frame))
        }
    };
    let path = match handles.reserve(HandleKind::Request, sender, &token) {
        Ok(path) => path,
        Err(ReserveError::InvalidOwner) => {
            return Err(io::Error::other(
                "the broker assigned a sender outside td-busd's unique-name shape",
            ))
        }
        Err(ReserveError::InvalidToken) => {
            return invalid_args(
                call,
                reply_serial,
                sender,
                "handle_token is not a valid object-path element",
            )
            .map(|frame| Outbound::reply(wants_reply, frame))
        }
        Err(ReserveError::Duplicate) => {
            return method_error(
                call.endian,
                reply_serial,
                call.serial,
                sender,
                "org.freedesktop.portal.Error.Exists",
                "that request handle is already active",
            )
            .map(|frame| Outbound::reply(wants_reply, frame))
        }
        Err(ReserveError::OwnerFull | ReserveError::Full) => {
            return method_error(
                call.endian,
                reply_serial,
                call.serial,
                sender,
                "org.freedesktop.DBus.Error.LimitsExceeded",
                "this portal has too many active handles",
            )
            .map(|frame| Outbound::reply(wants_reply, frame))
        }
    };
    let mut frames = Vec::with_capacity(2);
    if wants_reply {
        frames.push(method_return(
            call.endian,
            reply_serial,
            call.serial,
            sender,
            "o",
            |writer| writer.object_path(&path),
        )?);
    }
    let response_serial = next_serial_value(serials)?;
    frames.push(request_response(
        call.endian,
        response_serial,
        &path,
        sender,
        2,
    )?);
    Ok(Outbound {
        frames,
        retire: Some(path),
    })
}

fn background_token<'a>(call: &'a Message<'a>) -> Result<Option<&'a str>, &'static str> {
    if !exact_signature(call, "sa{sv}") {
        return Err("RequestBackground takes a parent string and options dictionary");
    }
    let [Value::Str(_parent), Value::Array(options)] = call.args() else {
        return Err("RequestBackground takes a parent string and options dictionary");
    };
    let entries = options
        .values(MAX_PORTAL_OPTIONS)
        .map_err(|_| "RequestBackground has too many options")?;
    let mut token = None;
    for entry in &entries {
        let pair = entry
            .as_seq()
            .ok_or("a RequestBackground option is not a dictionary entry")?
            .values(2)
            .map_err(|_| "a RequestBackground option is malformed")?;
        let [Value::Str(key), Value::Variant(value)] = pair.as_slice() else {
            return Err("a RequestBackground option has the wrong shape");
        };
        if *key != "handle_token" {
            continue;
        }
        if token.is_some() || value.signature() != "s" {
            return Err("handle_token must appear once as a string");
        }
        let values = value
            .values(1)
            .map_err(|_| "handle_token has a malformed variant")?;
        let Some(Value::Str(text)) = values.first() else {
            return Err("handle_token must be a string");
        };
        if !handles::valid_token(text) {
            return Err("handle_token is not a valid object-path element");
        }
        token = Some(*text);
    }
    Ok(token)
}

fn credentials_app_id(
    reply: &Message<'_>,
    policy: Option<&app_policy::Policy>,
) -> io::Result<Option<String>> {
    if reply.kind != MessageType::MethodReturn || reply.fields.signature != Some("a{sv}") {
        return Err(io::Error::other(
            "GetConnectionCredentials returned the wrong message shape",
        ));
    }
    let [Value::Array(entries)] = reply.args() else {
        return Err(io::Error::other(
            "GetConnectionCredentials returned no credential dictionary",
        ));
    };
    let mut uid = None;
    let mut app_id = None;
    for entry in entries.values(16).map_err(wire_error)? {
        let pair = entry
            .as_seq()
            .ok_or_else(|| io::Error::other("a credential is not a dictionary entry"))?
            .values(2)
            .map_err(wire_error)?;
        let [Value::Str(key), Value::Variant(value)] = pair.as_slice() else {
            return Err(io::Error::other("a credential has the wrong shape"));
        };
        match *key {
            "UnixUserID" => {
                if uid.is_some() || value.signature() != "u" {
                    return Err(io::Error::other(
                        "GetConnectionCredentials repeated or mistyped UnixUserID",
                    ));
                }
                let values = value.values(1).map_err(wire_error)?;
                let Some(Value::Uint32(value)) = values.first() else {
                    return Err(io::Error::other(
                        "GetConnectionCredentials malformed UnixUserID",
                    ));
                };
                uid = Some(*value);
            }
            "td.AppId" => {
                if app_id.is_some() || value.signature() != "s" {
                    return Err(io::Error::other(
                        "GetConnectionCredentials repeated or mistyped td.AppId",
                    ));
                }
                let values = value.values(1).map_err(wire_error)?;
                let Some(Value::Str(value)) = values.first() else {
                    return Err(io::Error::other(
                        "GetConnectionCredentials malformed td.AppId",
                    ));
                };
                app_id = Some((*value).to_string());
            }
            _ => {}
        }
    }
    let Some(app) = app_id else {
        return Ok(None);
    };
    let expected = policy.and_then(|policy| policy.for_name(&app));
    if !expected.is_some_and(|rule| Some(rule.uid) == uid) {
        return Err(io::Error::other(
            "broker UID and application do not match the immutable assignment",
        ));
    }
    Ok(Some(app))
}

fn download_grant_ready(path: &Path, owner: u32) -> bool {
    // The fixed parent is root-owned. A failed preparer may leave an empty
    // root-owned mountpoint; only the mapped human directory belongs to us.
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir() && metadata.uid() == owner)
}

fn refuse_open_file_identity(
    connection: &mut Connection,
    pending: &PendingOpen,
    text: &str,
) -> io::Result<()> {
    if !pending.wants_reply {
        return Ok(());
    }
    let serial = connection.next_serial()?;
    let frame = method_error(
        pending.endian,
        serial,
        pending.call_serial,
        &pending.owner,
        "org.freedesktop.portal.Error.NotAllowed",
        text,
    )?;
    connection.write_frame(&frame)
}

fn refuse_open_file_limit(connection: &mut Connection, pending: &PendingOpen) -> io::Result<()> {
    if !pending.wants_reply {
        return Ok(());
    }
    let serial = connection.next_serial()?;
    let frame = method_error(
        pending.endian,
        serial,
        pending.call_serial,
        &pending.owner,
        "org.freedesktop.DBus.Error.LimitsExceeded",
        "another FileChooser dialog is already active",
    )?;
    connection.write_frame(&frame)
}

fn refuse_open_file_reservation(
    connection: &mut Connection,
    pending: &PendingOpen,
    error: ReserveError,
) -> io::Result<()> {
    if matches!(error, ReserveError::InvalidOwner) {
        return Err(io::Error::other(
            "the broker assigned a sender outside td-busd's unique-name shape",
        ));
    }
    if !pending.wants_reply {
        return Ok(());
    }
    let (name, text) = match error {
        ReserveError::Duplicate => (
            "org.freedesktop.portal.Error.Exists",
            "that FileChooser Request already exists",
        ),
        ReserveError::OwnerFull | ReserveError::Full => (
            "org.freedesktop.DBus.Error.LimitsExceeded",
            "this portal has too many active handles",
        ),
        ReserveError::InvalidToken => (
            "org.freedesktop.DBus.Error.InvalidArgs",
            "the FileChooser handle token is invalid",
        ),
        ReserveError::InvalidOwner => return Ok(()),
    };
    let serial = connection.next_serial()?;
    let frame = method_error(
        pending.endian,
        serial,
        pending.call_serial,
        &pending.owner,
        name,
        text,
    )?;
    connection.write_frame(&frame)
}

fn file_chooser_response(
    endian: Endian,
    serial: u32,
    path: &str,
    destination: &str,
    outcome: &Result<file_chooser::Outcome, String>,
    filter: Option<&file_chooser::FileFilter>,
) -> io::Result<Vec<u8>> {
    if let Err(error) = outcome {
        eprintln!("td-portal: FileChooser {path} failed: {error}");
    }
    let response = file_chooser_response_code(outcome);
    message::Builder::signal(endian, path, handles::REQUEST_INTERFACE, "Response")
        .destination(destination)
        .serial(serial)
        .body("ua{sv}", |writer| {
            writer.uint32(response);
            match outcome {
                Ok(file_chooser::Outcome::Accepted(uris)) => writer.array("{sv}", |writer| {
                    writer.dict_entry(|writer| {
                        writer.string("uris")?;
                        writer.variant("as", |writer| {
                            writer.array("s", |writer| {
                                for uri in uris {
                                    writer.string(uri)?;
                                }
                                Ok(())
                            })
                        })
                    })?;
                    if let Some(filter) = filter {
                        writer.dict_entry(|writer| {
                            writer.string("current_filter")?;
                            writer.variant("(sa(us))", |writer| {
                                writer.structure(|writer| {
                                    writer.string(filter.label())?;
                                    writer.array("(us)", |writer| {
                                        writer.structure(|writer| {
                                            writer.uint32(0);
                                            writer.string(filter.pattern())
                                        })
                                    })
                                })
                            })
                        })?;
                    }
                    Ok(())
                }),
                Ok(file_chooser::Outcome::Cancelled) => writer.array("{sv}", |_| Ok(())),
                Ok(file_chooser::Outcome::Pending) | Err(_) => writer.array("{sv}", |_| Ok(())),
            }
        })
        .map_err(wire_error)?
        .encode()
        .map_err(message_error)
}

fn file_chooser_response_code(outcome: &Result<file_chooser::Outcome, String>) -> u32 {
    match outcome {
        Ok(file_chooser::Outcome::Accepted(_)) => 0,
        Ok(file_chooser::Outcome::Cancelled) => 1,
        Ok(file_chooser::Outcome::Pending) | Err(_) => 2,
    }
}

fn file_chooser_completion(
    endian: Endian,
    serial: u32,
    path: &str,
    destination: &str,
    outcome: &Result<file_chooser::Outcome, String>,
    filter: Option<&file_chooser::FileFilter>,
) -> io::Result<(Vec<u8>, String)> {
    let response = file_chooser_response_code(outcome);
    let frame = file_chooser_response(endian, serial, path, destination, outcome, filter)?;
    Ok((frame, file_chooser_completion_record(path, response)))
}

fn file_chooser_completion_record(path: &str, response: u32) -> String {
    format!("TD-PORTAL-FILE-CHOOSER-COMPLETED path={path} response={response}")
}

/// td-web's answer to its Request at `path`. Every chosen file is opened
/// read-only below `root`, the home view (`file_chooser::chosen_file`), so
/// one that cannot be (gone, a link, a dot-name, not regular, past
/// `MAX_WEB_FILE`) answers 2 with no descriptor sent. Then each file goes
/// as its own `File` signal carrying its one descriptor, in the order
/// chosen, and the `Response` follows, 0 with `td.files` their count; a
/// cancel answers 1. The paths stay in the portal, and nothing logs a
/// file's name.
fn deliver_chosen(
    connection: &mut Connection,
    path: &str,
    active: &ActiveDialog,
    outcome: Result<file_chooser::Outcome, String>,
    root: &Path,
) -> io::Result<()> {
    let mut opened: [Option<ChosenFile>; file_chooser::MAX_SELECTIONS] =
        std::array::from_fn(|_| None);
    // The dialog's errors and the opens' can name the person's files: a
    // fixed line is logged, with the Request's path alone.
    let failed = match outcome {
        Ok(file_chooser::Outcome::Accepted(uris)) => open_chosen(&uris, root, &mut opened).is_err(),
        Ok(file_chooser::Outcome::Cancelled) => false,
        Ok(file_chooser::Outcome::Pending) | Err(_) => true,
    };
    let response = if failed {
        eprintln!("td-portal: FileChooser {path}: td-web's files were not handed over");
        opened = std::array::from_fn(|_| None);
        2
    } else if opened.iter().all(Option::is_none) {
        1
    } else {
        0
    };
    let files = opened.iter().flatten().count();
    for (index, (file, name, length)) in opened.iter().flatten().enumerate() {
        let name = name.get(..*length).unwrap_or_default();
        // A name that is not UTF-8 goes as `file`: td-web shows it, no more.
        let name = core::str::from_utf8(name).unwrap_or("file");
        let serial = connection.next_serial()?;
        let frame = chosen_signal(active.endian, serial, path, &active.owner, index, name)?;
        connection
            .stream
            .set_write_timeout(Some(EXCHANGE_TIMEOUT))?;
        let fd = std::os::fd::AsRawFd::as_raw_fd(file);
        let sent = sys::send_with_fd(&connection.stream, &frame, fd);
        connection.stream.set_write_timeout(None)?;
        sent?;
    }
    let serial = connection.next_serial()?;
    let frame = descriptor_response(active.endian, serial, path, &active.owner, response, files)?;
    connection.write_frame(&frame)?;
    println!("{}", file_chooser_completion_record(path, response));
    io::stdout().flush()
}

/// A chosen file opened for td-web: its descriptor's file, its name's
/// bytes and their length.
type ChosenFile = (fs::File, [u8; file_chooser::MAX_CHOSEN_NAME], usize);

/// Every one of `uris` opened below `root` into `opened`, in order: the
/// first that cannot be, or one past the chooser's selections, refuses
/// the lot, which the caller then drops.
fn open_chosen(
    uris: &[String],
    root: &Path,
    opened: &mut [Option<ChosenFile>; file_chooser::MAX_SELECTIONS],
) -> Result<(), String> {
    if uris.len() > opened.len() {
        return Err("more files than a choice holds".into());
    }
    for (slot, uri) in opened.iter_mut().zip(uris) {
        let mut name = [0u8; file_chooser::MAX_CHOSEN_NAME];
        let (file, length) = file_chooser::chosen_file(root, uri, MAX_WEB_FILE, &mut name)?;
        *slot = Some((file, name, length));
    }
    Ok(())
}

/// One chosen file's signal to `destination`: its place in the choice,
/// its name and its descriptor, the message's one.
fn chosen_signal(
    endian: Endian,
    serial: u32,
    path: &str,
    destination: &str,
    index: usize,
    name: &str,
) -> io::Result<Vec<u8>> {
    let index = u32::try_from(index).map_err(|_| io::Error::other("a chosen file's index"))?;
    message::Builder::signal(endian, path, CHOSEN_INTERFACE, CHOSEN_MEMBER)
        .destination(destination)
        .serial(serial)
        .unix_fds(1)
        .body("ush", |writer| {
            writer.uint32(index);
            writer.string(name)?;
            writer.unix_fd(0);
            Ok(())
        })
        .map_err(wire_error)?
        .encode()
        .map_err(message_error)
}

/// The `Response` of a Request answered with descriptors: `td.files`, how
/// many `File` signals came before it, and no URI.
fn descriptor_response(
    endian: Endian,
    serial: u32,
    path: &str,
    destination: &str,
    response: u32,
    files: usize,
) -> io::Result<Vec<u8>> {
    let files = u32::try_from(files).map_err(|_| io::Error::other("the chosen files' count"))?;
    message::Builder::signal(endian, path, handles::REQUEST_INTERFACE, "Response")
        .destination(destination)
        .serial(serial)
        .body("ua{sv}", |writer| {
            writer.uint32(response);
            writer.array("{sv}", |writer| {
                if response != 0 {
                    return Ok(());
                }
                writer.dict_entry(|writer| {
                    writer.string("td.files")?;
                    writer.variant("u", |writer| {
                        writer.uint32(files);
                        Ok(())
                    })
                })
            })
        })
        .map_err(wire_error)?
        .encode()
        .map_err(message_error)
}

fn request_response(
    endian: Endian,
    serial: u32,
    path: &str,
    destination: &str,
    response: u32,
) -> io::Result<Vec<u8>> {
    message::Builder::signal(endian, path, handles::REQUEST_INTERFACE, "Response")
        .destination(destination)
        .serial(serial)
        .body("ua{sv}", |writer| {
            write_background_response(writer, response)
        })
        .map_err(wire_error)?
        .encode()
        .map_err(message_error)
}

fn write_background_response(writer: &mut Writer, response: u32) -> Result<(), WireError> {
    writer.uint32(response);
    writer.array("{sv}", |writer| {
        for key in ["background", "autostart"] {
            writer.dict_entry(|writer| {
                writer.string(key)?;
                writer.variant("b", |writer| {
                    writer.bool(false);
                    Ok(())
                })
            })?;
        }
        Ok(())
    })
}

fn session_closed(
    endian: Endian,
    serial: u32,
    path: &str,
    destination: &str,
) -> io::Result<Vec<u8>> {
    message::Builder::signal(endian, path, handles::SESSION_INTERFACE, "Closed")
        .destination(destination)
        .serial(serial)
        .body("a{sv}", |writer| writer.array("{sv}", |_| Ok(())))
        .map_err(wire_error)?
        .encode()
        .map_err(message_error)
}

fn read_all_reply(
    call: &Message<'_>,
    settings: &Settings,
    serial: u32,
    sender: &str,
) -> io::Result<Vec<u8>> {
    if !exact_signature(call, "as") {
        return invalid_args(call, serial, sender, "ReadAll takes one string array");
    }
    let Some(array) = call.args().first().and_then(Value::as_seq) else {
        return invalid_args(call, serial, sender, "ReadAll takes one string array");
    };
    let values = match array.values(MAX_NAMESPACE_FILTERS) {
        Ok(values) => values,
        Err(WireError::TooManyElements) => {
            return invalid_args(call, serial, sender, "too many ReadAll filters")
        }
        Err(error) => return Err(wire_error(error)),
    };
    let mut filters = Vec::with_capacity(values.len());
    for value in &values {
        let Some(filter) = value.as_str() else {
            return invalid_args(call, serial, sender, "ReadAll filters must be strings");
        };
        if filter.len() > MAX_NAMESPACE_BYTES {
            return invalid_args(call, serial, sender, "a ReadAll filter is too long");
        }
        filters.push(filter);
    }
    method_return(
        call.endian,
        serial,
        call.serial,
        sender,
        "a{sa{sv}}",
        |writer| settings.write_read_all(writer, &filters),
    )
}

fn read_reply(
    call: &Message<'_>,
    settings: &Settings,
    serial: u32,
    sender: &str,
) -> io::Result<Vec<u8>> {
    let Some((namespace, key)) = two_strings(call) else {
        return invalid_args(call, serial, sender, "Read takes namespace and key strings");
    };
    let Some(setting) = settings.setting(namespace, key) else {
        return method_error(
            call.endian,
            serial,
            call.serial,
            sender,
            "org.freedesktop.portal.Error.NotFound",
            "that setting is not published",
        );
    };
    method_return(call.endian, serial, call.serial, sender, "v", |writer| {
        setting.write_historical(writer)
    })
}

fn known_property_interface(interface: &str) -> bool {
    matches!(
        interface,
        SETTINGS_INTERFACE
            | SECRET_INTERFACE
            | BACKGROUND_INTERFACE
            | FILE_CHOOSER_INTERFACE
            | open_uri::INTERFACE
            | PROPERTIES_INTERFACE
            | INTROSPECT_INTERFACE
            | PEER_INTERFACE
    )
}

fn interface_version(interface: &str) -> Option<u32> {
    match interface {
        SECRET_INTERFACE => Some(1),
        SETTINGS_INTERFACE => Some(SETTINGS_VERSION),
        BACKGROUND_INTERFACE => Some(BACKGROUND_VERSION),
        FILE_CHOOSER_INTERFACE => Some(FILE_CHOOSER_VERSION),
        open_uri::INTERFACE => Some(open_uri::VERSION),
        _ => None,
    }
}

fn unknown_interface(call: &Message<'_>, serial: u32, sender: &str) -> io::Result<Vec<u8>> {
    method_error(
        call.endian,
        serial,
        call.serial,
        sender,
        UNKNOWN_INTERFACE_ERROR,
        UNKNOWN_INTERFACE_TEXT,
    )
}

fn unknown_object(
    call: &Message<'_>,
    serial: u32,
    sender: &str,
    text: &str,
) -> io::Result<Vec<u8>> {
    method_error(
        call.endian,
        serial,
        call.serial,
        sender,
        "org.freedesktop.DBus.Error.UnknownObject",
        text,
    )
}

fn unknown_property(call: &Message<'_>, serial: u32, sender: &str) -> io::Result<Vec<u8>> {
    method_error(
        call.endian,
        serial,
        call.serial,
        sender,
        "org.freedesktop.DBus.Error.UnknownProperty",
        "that portal property is not published",
    )
}

fn property_get_reply(call: &Message<'_>, serial: u32, sender: &str) -> io::Result<Vec<u8>> {
    let Some((interface, property)) = two_strings(call) else {
        return invalid_args(
            call,
            serial,
            sender,
            "Get takes interface and property strings",
        );
    };
    if !known_property_interface(interface) {
        return unknown_interface(call, serial, sender);
    }
    let Some(version) = interface_version(interface).filter(|_| property == "version") else {
        return unknown_property(call, serial, sender);
    };
    method_return(call.endian, serial, call.serial, sender, "v", |writer| {
        writer.variant("u", |writer| {
            writer.uint32(version);
            Ok(())
        })
    })
}

fn property_get_all_reply(call: &Message<'_>, serial: u32, sender: &str) -> io::Result<Vec<u8>> {
    if !exact_signature(call, "s") {
        return invalid_args(call, serial, sender, "GetAll takes one interface string");
    }
    let Some(interface) = call.args().first().and_then(Value::as_str) else {
        return invalid_args(call, serial, sender, "GetAll takes one interface string");
    };
    if !known_property_interface(interface) {
        return unknown_interface(call, serial, sender);
    }
    method_return(
        call.endian,
        serial,
        call.serial,
        sender,
        "a{sv}",
        |writer| match interface_version(interface) {
            Some(version) => writer.array("{sv}", |writer| {
                writer.dict_entry(|writer| {
                    writer.string("version")?;
                    writer.variant("u", |writer| {
                        writer.uint32(version);
                        Ok(())
                    })
                })
            }),
            _ => writer.array("{sv}", |_| Ok(())),
        },
    )
}

fn property_set_reply(call: &Message<'_>, serial: u32, sender: &str) -> io::Result<Vec<u8>> {
    if !exact_signature(call, "ssv") {
        return invalid_args(
            call,
            serial,
            sender,
            "Set takes interface, property, and variant arguments",
        );
    }
    let [Value::Str(interface), Value::Str(property), Value::Variant(_)] = call.args() else {
        return invalid_args(
            call,
            serial,
            sender,
            "Set takes interface, property, and variant arguments",
        );
    };
    if !known_property_interface(interface) {
        return unknown_interface(call, serial, sender);
    }
    if *property != "version" || interface_version(interface).is_none() {
        return unknown_property(call, serial, sender);
    }
    method_error(
        call.endian,
        serial,
        call.serial,
        sender,
        "org.freedesktop.DBus.Error.PropertyReadOnly",
        "the portal version is read-only",
    )
}

fn invalid_args(call: &Message<'_>, serial: u32, sender: &str, text: &str) -> io::Result<Vec<u8>> {
    method_error(
        call.endian,
        serial,
        call.serial,
        sender,
        "org.freedesktop.DBus.Error.InvalidArgs",
        text,
    )
}

fn method_return<F>(
    endian: Endian,
    serial: u32,
    reply_serial: u32,
    destination: &str,
    signature: &str,
    fill: F,
) -> io::Result<Vec<u8>>
where
    F: FnOnce(&mut Writer) -> Result<(), WireError>,
{
    message::Builder::method_return(endian, reply_serial)
        .destination(destination)
        .serial(serial)
        .body(signature, fill)
        .map_err(wire_error)?
        .encode()
        .map_err(message_error)
}

fn method_error(
    endian: Endian,
    serial: u32,
    reply_serial: u32,
    destination: &str,
    name: &str,
    text: &str,
) -> io::Result<Vec<u8>> {
    message::Builder::error(endian, name, reply_serial)
        .destination(destination)
        .serial(serial)
        .body("s", |writer| writer.string(text))
        .map_err(wire_error)?
        .encode()
        .map_err(message_error)
}

fn expected_read_all(settings: &Settings) -> io::Result<Vec<u8>> {
    let mut writer = Writer::new(Endian::Little);
    settings
        .write_read_all(&mut writer, &[APPEARANCE, GNOME_INTERFACE])
        .map_err(wire_error)?;
    Ok(writer.into_bytes())
}

fn expected_version() -> io::Result<Vec<u8>> {
    let mut writer = Writer::new(Endian::Little);
    writer
        .variant("u", |writer| {
            writer.uint32(SETTINGS_VERSION);
            Ok(())
        })
        .map_err(wire_error)?;
    Ok(writer.into_bytes())
}

fn probe(paths: &Paths) -> Result<(), String> {
    if current_uid()? != UI_UID {
        return Err(format!("td-portal probe must run as uid {UI_UID}"));
    }
    let settings = Settings::load(&paths.settings)?;
    let mut connection = Connection::open(&paths.bus, UI_UID)
        .map_err(|error| format!("cannot connect the portal probe: {error}"))?;
    let version = connection
        .call(
            PORTAL_NAME,
            PORTAL_PATH,
            PROPERTIES_INTERFACE,
            "Get",
            "ss",
            |writer| {
                writer.string(SETTINGS_INTERFACE)?;
                writer.string("version")
            },
        )
        .map_err(|error| format!("the Settings version call failed: {error}"))?;
    if version.signature != "v" || version.body != expected_version().map_err(|e| e.to_string())? {
        return Err("the live Settings version reply is not exact version 1".into());
    }
    let portal_sender = version.sender.clone();
    let all = connection
        .call(
            PORTAL_NAME,
            PORTAL_PATH,
            SETTINGS_INTERFACE,
            "ReadAll",
            "as",
            |writer| {
                writer.array("s", |writer| {
                    writer.string(APPEARANCE)?;
                    writer.string(GNOME_INTERFACE)
                })
            },
        )
        .map_err(|error| format!("the Settings.ReadAll call failed: {error}"))?;
    if all.signature != "a{sa{sv}}"
        || all.body != expected_read_all(&settings).map_err(|e| e.to_string())?
    {
        return Err("the live Settings.ReadAll reply differs from the session file".into());
    }
    let introspection = connection
        .call(
            PORTAL_NAME,
            PORTAL_PATH,
            INTROSPECT_INTERFACE,
            "Introspect",
            "",
            |_| Ok(()),
        )
        .map_err(|error| format!("the portal introspection call failed: {error}"))?;
    if introspection.sender != portal_sender
        || introspection
            .one_string()
            .map_err(|error| error.to_string())?
            != INTROSPECTION_XML
    {
        return Err("the live portal introspection reply is not exact".into());
    }
    for (interface, member) in UNAVAILABLE_INTERFACES {
        if INTROSPECTION_XML.contains(interface) {
            return Err(format!(
                "the unavailable {interface} portal appeared in live introspection"
            ));
        }
        require_unavailable_interface(&mut connection, &portal_sender, interface, member)?;
    }
    let secret_denial = connection
        .call_outcome(
            PORTAL_NAME,
            PORTAL_PATH,
            SECRET_INTERFACE,
            "Retrieve",
            "s",
            |writer| writer.string("main"),
        )
        .map_err(|error| format!("the unconfined credential probe failed: {error}"))?;
    require_exact_remote_error(
        secret_denial,
        &portal_sender,
        SECRET_INTERFACE,
        "Retrieve",
        "org.freedesktop.portal.Error.NotAllowed",
        "credential caller is not an authenticated application",
    )?;
    // OpenURI is live and refuses a file before reserving a Request; no
    // browser is needed to prove that.
    let file_refusal = connection
        .call_outcome(
            PORTAL_NAME,
            PORTAL_PATH,
            open_uri::INTERFACE,
            "OpenURI",
            "ssa{sv}",
            |writer| {
                writer.string("")?;
                writer.string("file:///etc/passwd")?;
                writer.array("{sv}", |_| Ok(()))
            },
        )
        .map_err(|error| format!("the OpenURI file probe failed: {error}"))?;
    require_exact_remote_error(
        file_refusal,
        &portal_sender,
        open_uri::INTERFACE,
        "OpenURI",
        UNSUPPORTED_OPEN,
        open_uri::UNSUPPORTED_FILE,
    )?;
    let unique = connection
        .unique
        .as_deref()
        .ok_or_else(|| "the portal probe has no unique name".to_string())?;
    let token = "td_probe_1";
    let request_path = handles::request_path(unique, token)
        .ok_or_else(|| "the portal probe cannot derive its Request path".to_string())?;
    let match_rule = format!(
        "type='signal',interface='{}',member='Response',path='{request_path}'",
        handles::REQUEST_INTERFACE
    );
    connection
        .call(BUS_NAME, BUS_PATH, BUS_NAME, "AddMatch", "s", |writer| {
            writer.string(&match_rule)
        })
        .and_then(|reply| reply.no_body())
        .map_err(|error| format!("cannot subscribe to Request.Response: {error}"))?;
    let request = connection
        .call_guarded(
            PORTAL_NAME,
            PORTAL_PATH,
            BACKGROUND_INTERFACE,
            "RequestBackground",
            CallGuard {
                signature: "sa{sv}",
                early_response_path: Some(&request_path),
            },
            |writer| {
                writer.string("")?;
                writer.array("{sv}", |writer| {
                    writer.dict_entry(|writer| {
                        writer.string("handle_token")?;
                        writer.variant("s", |writer| writer.string(token))
                    })
                })
            },
        )
        .map_err(|error| format!("the Background request call failed: {error}"))?;
    if request
        .one_object_path()
        .map_err(|error| error.to_string())?
        != request_path
    {
        return Err("the live Background reply returned another Request path".into());
    }
    let response = connection
        .wait_request_response(&request_path, &request.sender)
        .map_err(|error| format!("the Background request response failed: {error}"))?;
    if response.endian != Endian::Little
        || response.signature != "ua{sv}"
        || response.body != BACKGROUND_DENIAL_BODY
    {
        return Err("the live Background denial response is not exact".into());
    }
    println!("{READY_MARKER}");
    println!("{REQUEST_READY_MARKER}");
    println!("{UNAVAILABLE_READY_MARKER}");
    Ok(())
}

fn require_unavailable_interface(
    connection: &mut Connection,
    portal_sender: &str,
    interface: &str,
    member: &str,
) -> Result<(), String> {
    let get = connection
        .call_outcome(
            PORTAL_NAME,
            PORTAL_PATH,
            PROPERTIES_INTERFACE,
            "Get",
            "ss",
            |writer| {
                writer.string(interface)?;
                writer.string("version")
            },
        )
        .map_err(|error| format!("the unavailable {interface} Get call failed: {error}"))?;
    require_exact_remote_error(
        get,
        portal_sender,
        interface,
        "Properties.Get",
        UNKNOWN_INTERFACE_ERROR,
        UNKNOWN_INTERFACE_TEXT,
    )?;

    let get_all = connection
        .call_outcome(
            PORTAL_NAME,
            PORTAL_PATH,
            PROPERTIES_INTERFACE,
            "GetAll",
            "s",
            |writer| writer.string(interface),
        )
        .map_err(|error| format!("the unavailable {interface} GetAll call failed: {error}"))?;
    require_exact_remote_error(
        get_all,
        portal_sender,
        interface,
        "Properties.GetAll",
        UNKNOWN_INTERFACE_ERROR,
        UNKNOWN_INTERFACE_TEXT,
    )?;

    let direct = connection
        .call_outcome(PORTAL_NAME, PORTAL_PATH, interface, member, "", |_| Ok(()))
        .map_err(|error| format!("the unavailable {interface}.{member} call failed: {error}"))?;
    require_exact_remote_error(
        direct,
        portal_sender,
        interface,
        member,
        UNKNOWN_METHOD_ERROR,
        UNKNOWN_METHOD_TEXT,
    )
}

fn require_exact_remote_error(
    outcome: CallOutcome,
    portal_sender: &str,
    interface: &str,
    operation: &str,
    name: &str,
    text: &str,
) -> Result<(), String> {
    match outcome {
        CallOutcome::Return(_) => Err(format!(
            "the unavailable {interface} portal unexpectedly answered {operation}"
        )),
        CallOutcome::Error(error) => {
            let exact = error.is_exact_string(name, text).map_err(|decode| {
                format!("the unavailable {interface} {operation} error body is malformed: {decode}")
            })?;
            if error.sender == portal_sender && exact {
                Ok(())
            } else {
                Err(format!(
                    "the unavailable {interface} portal returned the wrong {operation} result: {}",
                    error.diagnostic(operation)
                ))
            }
        }
    }
}

#[cfg(test)]
fn unavailable_get_call(connection: &mut Connection, interface: &str) -> io::Result<CallOutcome> {
    connection.call_outcome(
        PORTAL_NAME,
        PORTAL_PATH,
        PROPERTIES_INTERFACE,
        "Get",
        "ss",
        |writer| {
            writer.string(interface)?;
            writer.string("version")
        },
    )
}

fn selftest() -> Result<(), String> {
    let settings = Settings::parse(settings::DEFAULT_CONFIG)?;
    let body = expected_read_all(&settings).map_err(|error| error.to_string())?;
    let values = wire::read_body(&body, "a{sa{sv}}", Endian::Little, Limits::NO_FDS)
        .map_err(|error| format!("selftest cannot decode Settings.ReadAll: {error}"))?;
    let count = values
        .first()
        .and_then(Value::as_seq)
        .ok_or_else(|| "selftest did not produce a namespace dictionary".to_string())?
        .values(NAMESPACE_COUNT)
        .map_err(|error| format!("selftest cannot walk Settings.ReadAll: {error}"))?
        .len();
    if count != NAMESPACE_COUNT {
        return Err(format!("selftest produced {count} namespaces"));
    }
    let mut handles = Handles::default();
    let session = handles
        .reserve(HandleKind::Session, ":1.1", "selftest")
        .map_err(|error| format!("selftest cannot reserve a Session: {error:?}"))?;
    let closed_bytes = session_closed(Endian::Little, 1, &session, ":1.1")
        .map_err(|error| format!("selftest cannot encode Session.Closed: {error}"))?;
    let (closed, consumed) = message::decode(&closed_bytes, 0)
        .map_err(|error| format!("selftest cannot decode Session.Closed: {error}"))?;
    if handles.lookup(&session, ":1.1") != Ok(HandleKind::Session)
        || handles.len() != 1
        || consumed != closed_bytes.len()
        || closed.kind != MessageType::Signal
        || closed.fields.path != Some(session.as_str())
        || closed.fields.destination != Some(":1.1")
        || !handles.retire(&session)
    {
        return Err("selftest cannot complete a Session lifecycle".into());
    }
    file_chooser::selftest()?;
    println!("TD-PORTAL-SELFTEST-OK");
    Ok(())
}

fn run_main(args: &[String]) -> Result<(), String> {
    let command = args.first().ok_or_else(usage)?;
    match command.as_str() {
        "supervise" => supervise(&parse_paths(args.get(1..).ok_or_else(usage)?, false)?),
        "run" => run(&parse_paths(args.get(1..).ok_or_else(usage)?, true)?),
        "probe" => probe(&parse_paths(args.get(1..).ok_or_else(usage)?, false)?),
        "selftest" if args.get(1).is_none() => selftest(),
        _ => Err(usage()),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(error) = run_main(&args) {
        eprintln!("td-portal: {error}");
        process::exit(1);
    }
}

#[cfg(test)]
mod confinement {
    #![allow(clippy::unwrap_used)]

    const SOURCES: &[(&str, &str)] = &[
        ("file_chooser.rs", include_str!("file_chooser.rs")),
        ("handles.rs", include_str!("handles.rs")),
        ("main.rs", include_str!("main.rs")),
        ("dialog.rs", include_str!("dialog.rs")),
        ("chooser.rs", include_str!("chooser.rs")),
        ("lib.rs", include_str!("lib.rs")),
        ("settings.rs", include_str!("settings.rs")),
        ("secret.rs", include_str!("secret.rs")),
        ("handoff.rs", include_str!("handoff.rs")),
        ("open_uri.rs", include_str!("open_uri.rs")),
        ("sys.rs", include_str!("../../td-secret/src/sys.rs")),
        ("scm.rs", include_str!("../../td-secret/src/scm.rs")),
        (
            "app_policy.rs",
            include_str!("../../td-busd/src/app_policy.rs"),
        ),
        (
            "bus_client.rs",
            include_str!("../../td-busd/src/bus_client.rs"),
        ),
        (
            "workload_accounts.rs",
            include_str!("../../engine/src/workload_accounts.rs"),
        ),
    ];
    const SYS: &str = include_str!("../../td-secret/src/sys.rs");
    const SCM: &str = include_str!("../../td-secret/src/scm.rs");

    fn production(source: &str) -> &str {
        // A source with no test section (lib.rs) is all production.
        source
            .split_once("#[cfg(test)]")
            .map_or(source, |(before, _)| before)
    }

    #[test]
    fn unsafe_is_the_instruction_and_received_descriptor_adoption() {
        let keyword = format!("un{}", "safe");
        let lint = format!("{keyword}_code");
        assert_eq!(
            SOURCES[2].1.matches(&format!("#![deny({lint})]")).count(),
            1
        );
        for (name, source) in SOURCES {
            let bare = production(source)
                .matches(&keyword)
                .count()
                .saturating_sub(production(source).matches(&lint).count());
            if *name == "sys.rs" {
                assert_eq!(bare, 2, "{name}");
                assert_eq!(
                    production(source)
                        .matches(&format!("#[allow({lint})]"))
                        .count(),
                    2
                );
            } else {
                assert_eq!(bare, 0, "{name}");
            }
        }
        assert_eq!(SYS.matches("core::arch::asm!").count(), 1);
        assert_eq!(SYS.matches("\"syscall\"").count(), 1);
    }

    #[test]
    fn syscall_and_descriptor_rosters_are_exact() {
        for pin in [
            "const SYS_CLOSE: usize = 3;",
            "const SYS_SENDMSG: usize = 46;",
            "const SYS_RECVMSG: usize = 47;",
            "const MSG_CMSG_CLOEXEC: i32 = 0x4000_0000;",
            "const MSG_NOSIGNAL: i32 = 0x4000;",
        ] {
            assert!(SYS.contains(pin), "missing syscall pin {pin}");
        }
        assert_eq!(SYS.matches("const SYS_").count(), 3);
        // The one ancillary kind lives in the safe child.
        assert!(SCM.contains("const SCM_RIGHTS: i32 = 1;"));
        // scm.rs reaches its parent only through these five names: a child
        // module sees every private item above it, so the import line is the
        // boundary, and a raw name, a syscall or an adoption is refused.
        let scm_production = production(SCM);
        assert_eq!(
            scm_production
                .matches("use super::{close_raw, raw_errno, recvmsg, sendmsg, CONTROL_CAPACITY};")
                .count(),
            1
        );
        assert_eq!(scm_production.matches("super::").count(), 1);
        assert!(!scm_production.contains("crate::"));
        assert_eq!(scm_production.matches("recvmsg(").count(), 1);
        assert_eq!(scm_production.matches("sendmsg(").count(), 1);
        for raw in [
            "asm!",
            "syscall",
            "SYS_",
            "from_raw_fd",
            "take_received",
            "ReceivedFd",
            "adopt(",
            "MSG_CMSG_CLOEXEC",
            "MSG_NOSIGNAL",
        ] {
            assert!(!scm_production.contains(raw), "scm.rs names {raw}");
        }
        assert_eq!(production(SYS).matches("syscall5(SYS_CLOSE,").count(), 1);
        assert_eq!(production(SYS).matches("SYS_SENDMSG,").count(), 1);
        assert_eq!(production(SYS).matches("SYS_RECVMSG,").count(), 1);
        assert!(!production(SYS).contains("/proc/self/fd"));
        assert_eq!(production(SYS).matches("File::from_raw_fd(").count(), 1);
        assert!(production(SYS).contains(
            r#"#[allow(unsafe_code)]
pub fn take_received(fd: RawFd) -> Result<File, String> {
    if fd < 0 {
        return Err(format!("invalid received descriptor {fd}"));
    }
    // SAFETY: callers pass one live descriptor just installed by recvmsg,
    // removed from its sole disposal queue. File now owns its only close.
    Ok(unsafe { File::from_raw_fd(fd) })
}"#
        ));
        // The dialog no longer passes Wayland descriptors itself: the shared
        // client owns the keymap fd and the SHM pool over its own recvmsg /
        // sendmsg surface (UNSAFE.md, td-ui). The portal's remaining descriptor
        // discipline is the secret store's, pinned in secret.rs's own tests.
    }

    #[test]
    fn only_the_dialog_reaches_the_toolkit_transport() {
        // td-ui/DESIGN.md requires each consumer to pin which files may name
        // the toolkit's transport and turn loop. Only `dialog.rs` drives the
        // client; `chooser.rs`, the open-with request, speaks the wire alone
        // and draws nothing; `file_chooser.rs` renders over the raster and
        // chrome bands and never reaches the client, so the chooser cannot
        // quietly open a second connection or drive the loop.
        // Scan production code only, so this test's own mention of the module
        // paths (and any in a doc comment) is not mistaken for a use.
        for (name, source) in SOURCES {
            if *name == "dialog.rs" {
                continue;
            }
            for module in ["td_ui::client", "td_ui::wayland"] {
                assert!(
                    !production(source).contains(module),
                    "{name} names {module}; only dialog.rs may"
                );
            }
        }
        let prod = |name: &str| production(SOURCES.iter().find(|(n, _)| *n == name).unwrap().1);
        // The boundary is real: dialog.rs names the client, so removing it
        // would be caught here; file_chooser renders without the transport.
        assert!(prod("dialog.rs").contains("td_ui::client"));
        assert!(prod("file_chooser.rs").contains("td_ui::raster"));
        assert!(!prod("file_chooser.rs").contains("td_ui::client"));
        let chooser = prod("chooser.rs");
        assert!(chooser.contains("td_ui::wire"));
        assert!(
            chooser
                .match_indices("td_ui::")
                .all(|(at, _)| chooser[at..].starts_with("td_ui::wire")),
            "chooser.rs names a td_ui module other than the wire"
        );
        assert!(!prod("file_chooser.rs").contains("td_ui::wire"));
    }

    #[test]
    fn confinement_inventory_covers_every_portal_source() {
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut actual = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("rs"))
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        actual.sort();
        let mut expected = SOURCES
            .iter()
            .filter(|(name, _)| {
                ![
                    "sys.rs",
                    "scm.rs",
                    "app_policy.rs",
                    "bus_client.rs",
                    "workload_accounts.rs",
                ]
                .contains(name)
            })
            .map(|(name, _)| (*name).to_string())
            .collect::<Vec<_>>();
        expected.sort();
        assert_eq!(actual, expected);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    pub(super) fn service_state() -> ServiceState {
        ServiceState {
            application_policy: Some(app_policy::Policy::from_tables(
                "td-bus-applications-v2\t1000\nfirefox\tservice\torg.mozilla.firefox\nmail\tservice\t\nnews\tservice\t\npdf\tservice\t\nweb\tservice\t\n",
                "td-accounts-v1\napplication\tfirefox\t65536\napplication\tmail\t65537\napplication\tnews\t65538\napplication\tpdf\t65541\napplication\tweb\t65540\n",
            ).unwrap()),
            // No handoff view, whatever the host has: a test makes its own.
            handoff: handoff::Handoff::at(std::path::PathBuf::from("/proc/self/td-no-handoff")),
            pdf_handoff: handoff::PdfHandoff(handoff::Handoff::at(std::path::PathBuf::from(
                "/proc/self/td-no-handoff",
            ))),
            ..ServiceState::default()
        }
    }

    #[test]
    fn mail_and_news_credential_identities_require_their_own_accounts() {
        let policy = app_policy::Policy::from_tables(
            "td-bus-applications-v2\t1000\nmail\tservice\t\nnews\tservice\t\n",
            "td-accounts-v1\napplication\tmail\t65537\napplication\tnews\t65538\n",
        )
        .unwrap();
        for (uid, name) in [(65537, "mail"), (65538, "news")] {
            let bytes = credentials_reply(41, uid, Some(name));
            let (reply, _) = message::decode(&bytes, 0).unwrap();
            assert_eq!(
                credentials_app_id(&reply, Some(&policy))
                    .unwrap()
                    .as_deref(),
                Some(name)
            );
            let bytes = credentials_reply(41, 1000, Some(name));
            let (reply, _) = message::decode(&bytes, 0).unwrap();
            assert!(credentials_app_id(&reply, Some(&policy)).is_err());
        }
        let bytes = credentials_reply(41, 1000, None);
        let (reply, _) = message::decode(&bytes, 0).unwrap();
        assert_eq!(credentials_app_id(&reply, Some(&policy)).unwrap(), None);
    }

    #[test]
    fn credential_identity_requires_the_assigned_external_uid_and_broker_app() {
        let state = service_state();
        for (uid, name, allowed) in [
            (65536, "firefox", true),
            (65537, "mail", true),
            (1000, "mail", false),
            (65536, "mail", false),
            (65537, "firefox", false),
            (0, "firefox", false),
            (65540, "unknown", false),
        ] {
            let bytes = credentials_reply(41, uid, Some(name));
            let (reply, _) = message::decode(&bytes, 0).unwrap();
            assert_eq!(
                credentials_app_id(&reply, state.application_policy.as_ref()).is_ok(),
                allowed
            );
            assert!(credentials_app_id(&reply, None).is_err());
        }
    }

    #[test]
    fn download_grant_requires_an_owned_directory_without_following_links() {
        let root = std::env::temp_dir().join(format!("td-portal-grant-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let owner = fs::metadata(&root).unwrap().uid();
        assert!(download_grant_ready(&root, owner));
        assert!(!download_grant_ready(&root, owner.wrapping_add(1)));
        let file = root.join("file");
        fs::write(&file, b"data").unwrap();
        assert!(!download_grant_ready(&file, owner));
        let link = root.join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        assert!(!download_grant_ready(&link, owner));
        assert!(!download_grant_ready(&root.join("missing"), owner));
        fs::remove_dir_all(root).unwrap();
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    fn call<F>(interface: &str, member: &str, signature: &str, fill: F) -> Vec<u8>
    where
        F: FnOnce(&mut Writer) -> Result<(), WireError>,
    {
        call_at(PORTAL_PATH, ":1.9", interface, member, signature, fill)
    }

    fn call_at<F>(
        path: &str,
        sender: &str,
        interface: &str,
        member: &str,
        signature: &str,
        fill: F,
    ) -> Vec<u8>
    where
        F: FnOnce(&mut Writer) -> Result<(), WireError>,
    {
        message::Builder::method_call(Endian::Little, path, Some(interface), member)
            .destination(PORTAL_NAME)
            .sender(sender)
            .serial(7)
            .body(signature, fill)
            .unwrap()
            .encode()
            .unwrap()
    }

    fn open_file_call<F>(fill_options: F) -> Vec<u8>
    where
        F: FnOnce(&mut Writer) -> Result<(), WireError>,
    {
        call(FILE_CHOOSER_INTERFACE, "OpenFile", "ssa{sv}", |writer| {
            writer.string("wayland:0123456789abcdef")?;
            writer.string("Choose a file")?;
            writer.array("{sv}", fill_options)
        })
    }

    /// `td.descriptors` is read once, a boolean, and refused beside
    /// `directory`; without it a request takes URIs.
    #[test]
    fn td_descriptors_is_read_and_refused_for_a_directory() {
        let parsed = |options: &[(&str, bool)]| {
            let call = open_file_call(|writer| {
                for (key, value) in options {
                    writer.dict_entry(|writer| {
                        writer.string(key)?;
                        writer.variant("b", |writer| {
                            writer.bool(*value);
                            Ok(())
                        })
                    })?;
                }
                Ok(())
            });
            let (call, _) = message::decode(&call, 0).unwrap();
            parse_open_file(&call).map(|open| open.descriptors)
        };
        assert!(parsed(&[("td.descriptors", true)]).unwrap());
        assert!(!parsed(&[]).unwrap());
        assert!(!parsed(&[("td.descriptors", false)]).unwrap());
        assert!(parsed(&[("td.descriptors", true), ("td.descriptors", true)]).is_err());
        assert!(parsed(&[("td.descriptors", true), ("directory", true)]).is_err());
        assert!(parsed(&[("td.descriptors", true), ("multiple", true)]).unwrap());
        // A descriptor caller's dialog hides dot-names: the spawn's wiring,
        // which no test here reaches without a compositor.
        let main = include_str!("main.rs");
        let wiring = ["hide_dots", ": pending.descriptors,"].concat();
        assert_eq!(main.matches(&wiring).count(), 1);
    }

    fn write_file_filter(
        writer: &mut Writer,
        label: &str,
        rules: &[(u32, &str)],
    ) -> Result<(), WireError> {
        writer.structure(|writer| {
            writer.string(label)?;
            writer.array("(us)", |writer| {
                for (kind, pattern) in rules {
                    writer.structure(|writer| {
                        writer.uint32(*kind);
                        writer.string(pattern)
                    })?;
                }
                Ok(())
            })
        })
    }

    fn credentials_reply(reply_serial: u32, uid: u32, app_id: Option<&str>) -> Vec<u8> {
        message::Builder::method_return(Endian::Little, reply_serial)
            .sender(BUS_NAME)
            .destination(":1.10")
            .serial(90)
            .body("a{sv}", |writer| {
                writer.array("{sv}", |writer| {
                    writer.dict_entry(|writer| {
                        writer.string("UnixUserID")?;
                        writer.variant("u", |writer| {
                            writer.uint32(uid);
                            Ok(())
                        })
                    })?;
                    if let Some(app_id) = app_id {
                        writer.dict_entry(|writer| {
                            writer.string("td.AppId")?;
                            writer.variant("s", |writer| writer.string(app_id))
                        })?;
                    }
                    Ok(())
                })
            })
            .unwrap()
            .encode()
            .unwrap()
    }

    fn malformed_credentials_reply(reply_serial: u32) -> Vec<u8> {
        message::Builder::method_return(Endian::Little, reply_serial)
            .sender(BUS_NAME)
            .destination(":1.10")
            .serial(90)
            .body("s", |writer| writer.string("not a credential dictionary"))
            .unwrap()
            .encode()
            .unwrap()
    }

    fn pending_open(owner: &str, token: &str) -> PendingOpen {
        PendingOpen {
            endian: Endian::Little,
            call_serial: 7,
            owner: owner.into(),
            wants_reply: true,
            token: token.into(),
            title: "Choose a file".into(),
            parent_handle: String::new(),
            mode: file_chooser::Mode::OpenFile { multiple: false },
            accept_label: None,
            filter: None,
            descriptors: false,
        }
    }

    fn dispatch_one(call: &Message<'_>, settings: &Settings, serial: u32) -> Vec<u8> {
        let mut handles = Handles::default();
        let mut serials = serial.saturating_sub(1);
        let outbound = dispatch(call, settings, &mut handles, &mut serials).unwrap();
        assert!(outbound.retire.is_none());
        assert_eq!(outbound.frames.len(), 1);
        outbound.frames.into_iter().next().unwrap()
    }

    #[test]
    fn the_three_commands_have_closed_flag_grammars() {
        let base = strings(&[
            "--bus",
            "/run/user/1000/bus",
            "--settings",
            "/etc/td-settings",
        ]);
        assert!(parse_paths(&base, false).is_ok());
        assert!(parse_paths(&base, true).is_err());
        let mut run = base.clone();
        run.extend(strings(&[
            "--activation-token",
            "00112233445566778899aabbccddeeff",
        ]));
        assert!(parse_paths(&run, true).is_ok());
        for bad in [
            strings(&["--bus", "relative", "--settings", "/etc/x"]),
            strings(&[
                "--bus",
                "/run/bus",
                "--bus",
                "/run/other",
                "--settings",
                "/etc/x",
            ]),
            strings(&["--bus", "/run/bus", "--settings", "/etc/x", "--extra", "x"]),
        ] {
            assert!(parse_paths(&bad, false).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn open_file_parser_accepts_the_supported_portal_shape() {
        let bytes = open_file_call(|writer| {
            writer.dict_entry(|writer| {
                writer.string("handle_token")?;
                writer.variant("s", |writer| writer.string("pick_7"))
            })?;
            writer.dict_entry(|writer| {
                writer.string("multiple")?;
                writer.variant("b", |writer| {
                    writer.bool(true);
                    Ok(())
                })
            })?;
            writer.dict_entry(|writer| {
                writer.string("modal")?;
                writer.variant("b", |writer| {
                    writer.bool(true);
                    Ok(())
                })
            })?;
            writer.dict_entry(|writer| {
                writer.string("future-option")?;
                writer.variant("s", |writer| writer.string("ignored"))
            })
        });
        let (call, _) = message::decode(&bytes, 0).unwrap();
        let parsed = parse_open_file(&call).unwrap();
        assert_eq!(parsed.token, "pick_7");
        assert_eq!(parsed.title, "Choose a file");
        assert_eq!(parsed.parent_handle, "0123456789abcdef");
        assert_eq!(parsed.mode, file_chooser::Mode::OpenFile { multiple: true });

        let malformed = call_at(
            PORTAL_PATH,
            ":1.9",
            FILE_CHOOSER_INTERFACE,
            "OpenFile",
            "ssa{sv}",
            |writer| {
                writer.string("wayland:not a handle")?;
                writer.string("Choose")?;
                writer.array("{sv}", |_| Ok(()))
            },
        );
        let (malformed, _) = message::decode(&malformed, 0).unwrap();
        assert_eq!(parse_open_file(&malformed).unwrap_err().name, INVALID_OPEN);

        let empty_title = call_at(
            PORTAL_PATH,
            ":1.9",
            FILE_CHOOSER_INTERFACE,
            "OpenFile",
            "ssa{sv}",
            |writer| {
                writer.string("wayland:0123456789abcdef")?;
                writer.string("")?;
                writer.array("{sv}", |_| Ok(()))
            },
        );
        let (empty_title, _) = message::decode(&empty_title, 0).unwrap();
        assert_eq!(parse_open_file(&empty_title).unwrap().title, "");

        let maximum_title = "a".repeat(MAX_FILE_CHOOSER_TITLE_BYTES);
        let maximum = call_at(
            PORTAL_PATH,
            ":1.9",
            FILE_CHOOSER_INTERFACE,
            "OpenFile",
            "ssa{sv}",
            |writer| {
                writer.string("wayland:0123456789abcdef")?;
                writer.string(&maximum_title)?;
                writer.array("{sv}", |_| Ok(()))
            },
        );
        let (maximum, _) = message::decode(&maximum, 0).unwrap();
        assert_eq!(
            parse_open_file(&maximum).unwrap().title.len(),
            MAX_FILE_CHOOSER_TITLE_BYTES
        );
    }

    #[test]
    fn accept_label_and_firefox_filter_list_select_all_files() {
        let accept_label = open_file_call(|writer| {
            writer.dict_entry(|writer| {
                writer.string("accept_label")?;
                writer.variant("s", |writer| writer.string("Select"))
            })
        });
        let (accept_label, _) = message::decode(&accept_label, 0).unwrap();
        assert_eq!(
            parse_open_file(&accept_label)
                .unwrap()
                .accept_label
                .as_deref(),
            Some("Select")
        );

        let firefox = open_file_call(|writer| {
            writer.dict_entry(|writer| {
                writer.string("filters")?;
                writer.variant("a(sa(us))", |writer| {
                    writer.array("(sa(us))", |writer| {
                        for (label, rules) in [
                            ("All Files", &[(0, "*")][..]),
                            ("HTML Files", &[(0, "*.html"), (1, "text/html")][..]),
                            ("Text Files", &[(1, "text/plain")][..]),
                            ("Image Files", &[(1, "image/png"), (1, "image/jpeg")][..]),
                            ("XML Files", &[(0, "*.xml")][..]),
                            ("PDF Files", &[(1, "application/pdf")][..]),
                        ] {
                            write_file_filter(writer, label, rules)?;
                        }
                        Ok(())
                    })
                })
            })?;
            writer.dict_entry(|writer| {
                writer.string("current_filter")?;
                writer.variant("(sa(us))", |writer| {
                    write_file_filter(writer, "All Files", &[(0, "*")])
                })
            })
        });
        let (firefox, _) = message::decode(&firefox, 0).unwrap();
        let parsed = parse_open_file(&firefox).unwrap();
        let filter = parsed.filter.unwrap();
        assert_eq!(filter.label(), "All Files");
        assert_eq!(filter.pattern(), "*");

        let standalone_current = open_file_call(|writer| {
            writer.dict_entry(|writer| {
                writer.string("current_filter")?;
                writer.variant("(sa(us))", |writer| {
                    writer.structure(|writer| {
                        writer.string("All Files")?;
                        writer.array("(us)", |writer| {
                            writer.structure(|writer| {
                                writer.uint32(0);
                                writer.string("*")
                            })
                        })
                    })
                })
            })
        });
        let (standalone_current, _) = message::decode(&standalone_current, 0).unwrap();
        assert_eq!(
            parse_open_file(&standalone_current).unwrap_err().name,
            UNSUPPORTED_OPEN
        );
    }

    #[test]
    fn a_non_all_files_current_filter_remains_explicitly_unsupported() {
        let selected_text = open_file_call(|writer| {
            writer.dict_entry(|writer| {
                writer.string("filters")?;
                writer.variant("a(sa(us))", |writer| {
                    writer.array("(sa(us))", |writer| {
                        write_file_filter(writer, "All Files", &[(0, "*")])?;
                        write_file_filter(writer, "Text", &[(0, "*.txt")])
                    })
                })
            })?;
            writer.dict_entry(|writer| {
                writer.string("current_filter")?;
                writer.variant("(sa(us))", |writer| {
                    write_file_filter(writer, "Text", &[(0, "*.txt")])
                })
            })
        });
        let (selected_text, _) = message::decode(&selected_text, 0).unwrap();
        assert_eq!(
            parse_open_file(&selected_text).unwrap_err().name,
            UNSUPPORTED_OPEN
        );

        let multiple_without_current = open_file_call(|writer| {
            writer.dict_entry(|writer| {
                writer.string("filters")?;
                writer.variant("a(sa(us))", |writer| {
                    writer.array("(sa(us))", |writer| {
                        write_file_filter(writer, "All Files", &[(0, "*")])?;
                        write_file_filter(writer, "Text", &[(0, "*.txt")])
                    })
                })
            })
        });
        let (multiple_without_current, _) = message::decode(&multiple_without_current, 0).unwrap();
        assert_eq!(
            parse_open_file(&multiple_without_current).unwrap_err().name,
            UNSUPPORTED_OPEN
        );

        let oversized = "x".repeat(257);
        let invalid_after_mime = open_file_call(|writer| {
            writer.dict_entry(|writer| {
                writer.string("filters")?;
                writer.variant("a(sa(us))", |writer| {
                    writer.array("(sa(us))", |writer| {
                        writer.structure(|writer| {
                            writer.string("Mixed")?;
                            writer.array("(us)", |writer| {
                                writer.structure(|writer| {
                                    writer.uint32(1);
                                    writer.string("text/plain")
                                })?;
                                writer.structure(|writer| {
                                    writer.uint32(2);
                                    writer.string(&oversized)
                                })
                            })
                        })
                    })
                })
            })
        });
        let (invalid_after_mime, _) = message::decode(&invalid_after_mime, 0).unwrap();
        assert_eq!(
            parse_open_file(&invalid_after_mime).unwrap_err().name,
            INVALID_OPEN
        );
    }

    #[test]
    fn file_filter_and_rule_counts_have_exact_closed_bounds() {
        let filters_at_limit = open_file_call(|writer| {
            writer.dict_entry(|writer| {
                writer.string("filters")?;
                writer.variant("a(sa(us))", |writer| {
                    writer.array("(sa(us))", |writer| {
                        for index in 0..32 {
                            write_file_filter(writer, &format!("All Files {index}"), &[(0, "*")])?;
                        }
                        Ok(())
                    })
                })
            })?;
            writer.dict_entry(|writer| {
                writer.string("current_filter")?;
                writer.variant("(sa(us))", |writer| {
                    write_file_filter(writer, "All Files 31", &[(0, "*")])
                })
            })
        });
        let (filters_at_limit, _) = message::decode(&filters_at_limit, 0).unwrap();
        assert_eq!(
            parse_open_file(&filters_at_limit)
                .unwrap()
                .filter
                .unwrap()
                .label(),
            "All Files 31"
        );

        let filters_over_limit = open_file_call(|writer| {
            writer.dict_entry(|writer| {
                writer.string("filters")?;
                writer.variant("a(sa(us))", |writer| {
                    writer.array("(sa(us))", |writer| {
                        for index in 0..33 {
                            write_file_filter(writer, &format!("All Files {index}"), &[(0, "*")])?;
                        }
                        Ok(())
                    })
                })
            })
        });
        let (filters_over_limit, _) = message::decode(&filters_over_limit, 0).unwrap();
        let error = parse_open_file(&filters_over_limit).unwrap_err();
        assert_eq!(error.name, INVALID_OPEN);
        assert_eq!(error.text, "filters exceeds 32 entries");

        let rules_at_limit = open_file_call(|writer| {
            writer.dict_entry(|writer| {
                writer.string("filters")?;
                writer.variant("a(sa(us))", |writer| {
                    writer.array("(sa(us))", |writer| {
                        let rules = vec![(0, "*"); 32];
                        write_file_filter(writer, "Many Rules", &rules)
                    })
                })
            })
        });
        let (rules_at_limit, _) = message::decode(&rules_at_limit, 0).unwrap();
        assert_eq!(
            parse_open_file(&rules_at_limit).unwrap_err().name,
            UNSUPPORTED_OPEN
        );

        let rules_over_limit = open_file_call(|writer| {
            writer.dict_entry(|writer| {
                writer.string("filters")?;
                writer.variant("a(sa(us))", |writer| {
                    writer.array("(sa(us))", |writer| {
                        let rules = vec![(0, "*"); 33];
                        write_file_filter(writer, "Too Many Rules", &rules)
                    })
                })
            })
        });
        let (rules_over_limit, _) = message::decode(&rules_over_limit, 0).unwrap();
        let error = parse_open_file(&rules_over_limit).unwrap_err();
        assert_eq!(error.name, INVALID_OPEN);
        assert_eq!(error.text, "a file filter exceeds 32 rules");
    }

    #[test]
    fn save_methods_are_advertised_but_explicitly_unsupported() {
        let chooser = INTROSPECTION_XML
            .split("<interface name=")
            .find(|block| block.starts_with("\"org.freedesktop.portal.FileChooser\""))
            .unwrap();
        for method in ["OpenFile", "SaveFile", "SaveFiles"] {
            let needle = format!("<method name=\"{method}\">");
            assert_eq!(chooser.matches(&needle).count(), 1);
        }
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        for method in ["SaveFile", "SaveFiles"] {
            let bytes = call(FILE_CHOOSER_INTERFACE, method, "ssa{sv}", |writer| {
                writer.string("")?;
                writer.string("Save")?;
                writer.array("{sv}", |_| Ok(()))
            });
            let (request, _) = message::decode(&bytes, 0).unwrap();
            let reply = dispatch_one(&request, &settings, 12);
            let (reply, _) = message::decode(&reply, 0).unwrap();
            assert_eq!(reply.fields.error_name, Some(UNSUPPORTED_OPEN));

            let malformed = call(FILE_CHOOSER_INTERFACE, method, "s", |writer| {
                writer.string("bad")
            });
            let (malformed, _) = message::decode(&malformed, 0).unwrap();
            let reply = dispatch_one(&malformed, &settings, 13);
            let (reply, _) = message::decode(&reply, 0).unwrap();
            assert_eq!(reply.fields.error_name, Some(INVALID_OPEN));
        }
    }

    #[test]
    fn open_file_first_queries_the_broker_for_its_sender_identity() {
        let bytes = open_file_call(|writer| {
            writer.dict_entry(|writer| {
                writer.string("handle_token")?;
                writer.variant("s", |writer| writer.string("brokered"))
            })
        });
        let (call, _) = message::decode(&bytes, 0).unwrap();
        let (service_stream, mut broker_stream) = UnixStream::pair().unwrap();
        broker_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut connection = Connection {
            stream: service_stream,
            serial: 40,
            unique: Some(":1.10".into()),
            until: None,
            setup_events: Vec::new(),
        };
        let mut state = service_state();
        begin_open_file(&mut connection, &mut state, &call).unwrap();
        let IncomingFrame::Message(query) = read_frame(&mut broker_stream).unwrap() else {
            panic!("identity query was not a complete frame");
        };
        let (query, _) = message::decode(&query, 0).unwrap();
        assert_eq!(query.fields.destination, Some(BUS_NAME));
        assert_eq!(query.fields.member, Some("GetConnectionCredentials"));
        assert_eq!(query.args(), vec![Value::Str(":1.9")]);
        assert_eq!(state.pending.len(), 1);
        assert_eq!(connection.serial, 41);
    }

    #[test]
    fn open_file_identity_queries_have_global_and_per_owner_ceilings() {
        assert_eq!(MAX_QUEUED_SERVICE_EVENTS, 32);
        assert_eq!(MAX_PENDING_OPENS + 1, MAX_PENDING_IDENTITIES);
        assert_eq!(
            MAX_PENDING_OPENS_PER_OWNER + 1,
            MAX_PENDING_IDENTITIES_PER_OWNER
        );
        let bytes = open_file_call(|writer| {
            writer.dict_entry(|writer| {
                writer.string("handle_token")?;
                writer.variant("s", |writer| writer.string("bounded"))
            })
        });
        let (call, _) = message::decode(&bytes, 0).unwrap();
        for global in [false, true] {
            let (service_stream, mut broker_stream) = UnixStream::pair().unwrap();
            broker_stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut connection = Connection {
                stream: service_stream,
                serial: 40,
                unique: Some(":1.10".into()),
                until: None,
                setup_events: Vec::new(),
            };
            let mut state = service_state();
            let count = if global {
                MAX_PENDING_OPENS
            } else {
                MAX_PENDING_OPENS_PER_OWNER
            };
            for index in 0..count {
                let owner = if global {
                    format!(":1.{}", index + 100)
                } else {
                    ":1.9".into()
                };
                state
                    .pending
                    .insert(index as u32 + 1, pending_open(&owner, "existing"));
            }
            begin_open_file(&mut connection, &mut state, &call).unwrap();
            let IncomingFrame::Message(error) = read_frame(&mut broker_stream).unwrap() else {
                panic!("identity ceiling refusal was not a complete frame");
            };
            let (error, _) = message::decode(&error, 0).unwrap();
            assert_eq!(
                error.fields.error_name,
                Some("org.freedesktop.DBus.Error.LimitsExceeded")
            );
            assert_eq!(state.pending.len(), count);
            assert_eq!(connection.serial, 41);
        }
    }

    #[test]
    fn active_audits_share_open_file_identity_ceilings() {
        let bytes = open_file_call(|_| Ok(()));
        let (call, _) = message::decode(&bytes, 0).unwrap();
        for global in [false, true] {
            let (service_stream, mut broker_stream) = UnixStream::pair().unwrap();
            broker_stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut connection = Connection {
                stream: service_stream,
                serial: 40,
                unique: Some(":1.10".into()),
                until: None,
                setup_events: Vec::new(),
            };
            let mut state = service_state();
            let path = "/org/freedesktop/portal/desktop/request/1_8/audit";
            let audit_owner = if global { ":1.8" } else { ":1.9" };
            state.active.insert(
                path.into(),
                ActiveDialog {
                    owner: audit_owner.into(),
                    endian: Endian::Little,
                    cancel: None,
                    presented: true,
                    cancelled: false,
                    filter: None,
                    descriptors: false,
                },
            );
            state.pending_audits.insert(1, path.into());
            let count = if global {
                MAX_PENDING_IDENTITIES - 1
            } else {
                MAX_PENDING_IDENTITIES_PER_OWNER - 1
            };
            for index in 0..count {
                let owner = if global {
                    format!(":1.{}", index + 100)
                } else {
                    ":1.9".into()
                };
                state
                    .pending
                    .insert(index as u32 + 2, pending_open(&owner, "existing"));
            }
            begin_open_file(&mut connection, &mut state, &call).unwrap();
            let IncomingFrame::Message(error) = read_frame(&mut broker_stream).unwrap() else {
                panic!("shared identity ceiling refusal was not a complete frame");
            };
            let (error, _) = message::decode(&error, 0).unwrap();
            assert_eq!(
                error.fields.error_name,
                Some("org.freedesktop.DBus.Error.LimitsExceeded")
            );
            assert_eq!(pending_identity_count(&state), count + 1);
        }
    }

    #[test]
    fn owner_audits_keep_a_reserved_lane_through_saturation() {
        for global in [false, true] {
            let (service_stream, mut broker_stream) = UnixStream::pair().unwrap();
            broker_stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut connection = Connection {
                stream: service_stream,
                serial: 40,
                unique: Some(":1.10".into()),
                until: None,
                setup_events: Vec::new(),
            };
            let mut state = service_state();
            let path = "/org/freedesktop/portal/desktop/request/1_9/audit";
            state.active.insert(
                path.into(),
                ActiveDialog {
                    owner: ":1.9".into(),
                    endian: Endian::Little,
                    cancel: None,
                    presented: true,
                    cancelled: false,
                    filter: None,
                    descriptors: false,
                },
            );
            let count = if global {
                MAX_PENDING_OPENS
            } else {
                MAX_PENDING_OPENS_PER_OWNER
            };
            for index in 0..count {
                let owner = if global {
                    format!(":1.{}", index + 100)
                } else {
                    ":1.9".into()
                };
                state
                    .pending
                    .insert(index as u32 + 1, pending_open(&owner, "existing"));
            }
            begin_active_audit(&mut connection, &mut state).unwrap();
            let IncomingFrame::Message(first_query) = read_frame(&mut broker_stream).unwrap()
            else {
                panic!("reserved owner audit was not a complete frame");
            };
            let (first_query, _) = message::decode(&first_query, 0).unwrap();
            assert_eq!(first_query.fields.member, Some("GetConnectionCredentials"));
            assert_eq!(
                state.pending_audits.get(&41).map(String::as_str),
                Some(path)
            );
            assert_eq!(pending_identity_count(&state), count + 1);
            assert!(pending_identity_count(&state) <= MAX_PENDING_IDENTITIES);
            assert!(
                pending_identity_count_for_owner(&state, ":1.9")
                    <= MAX_PENDING_IDENTITIES_PER_OWNER
            );

            let live = credentials_reply(41, 65536, Some("firefox"));
            let (live, _) = message::decode(&live, 0).unwrap();
            assert!(consume_active_audit_reply(&mut connection, &mut state, &live).unwrap());
            assert!(state.pending_audits.is_empty());

            let bytes = open_file_call(|_| Ok(()));
            let (call, _) = message::decode(&bytes, 0).unwrap();
            begin_open_file(&mut connection, &mut state, &call).unwrap();
            let IncomingFrame::Message(refusal) = read_frame(&mut broker_stream).unwrap() else {
                panic!("saturated OpenFile refusal was not a complete frame");
            };
            let (refusal, _) = message::decode(&refusal, 0).unwrap();
            assert_eq!(
                refusal.fields.error_name,
                Some("org.freedesktop.DBus.Error.LimitsExceeded")
            );

            begin_active_audit(&mut connection, &mut state).unwrap();
            let IncomingFrame::Message(second_query) = read_frame(&mut broker_stream).unwrap()
            else {
                panic!("second reserved owner audit was not a complete frame");
            };
            let (second_query, _) = message::decode(&second_query, 0).unwrap();
            assert_eq!(second_query.fields.member, Some("GetConnectionCredentials"));
            assert_eq!(
                state.pending_audits.get(&43).map(String::as_str),
                Some(path)
            );
        }
    }

    /// The audit of an open dialog asks for the application it was admitted
    /// for: td-web where the files go as descriptors, Firefox otherwise.
    #[test]
    fn an_audit_keeps_the_dialog_of_the_application_it_admitted() {
        let (firefox, web) = ((65536, "firefox"), (65540, "web"));
        for (descriptors, (uid, app_id), kept) in [
            (false, firefox, true),
            (true, web, true),
            (false, web, false),
            (true, firefox, false),
        ] {
            let (service_stream, _broker_stream) = UnixStream::pair().unwrap();
            let mut connection = Connection {
                stream: service_stream,
                serial: 40,
                unique: Some(":1.10".into()),
                until: None,
                setup_events: Vec::new(),
            };
            let mut state = service_state();
            let path = "/org/freedesktop/portal/desktop/request/1_9/audited";
            state.active.insert(
                path.into(),
                ActiveDialog {
                    owner: ":1.9".into(),
                    endian: Endian::Little,
                    cancel: None,
                    presented: true,
                    cancelled: false,
                    filter: None,
                    descriptors,
                },
            );
            state.pending_audits.insert(41, path.into());
            let reply = credentials_reply(41, uid, Some(app_id));
            let (reply, _) = message::decode(&reply, 0).unwrap();
            assert!(consume_active_audit_reply(&mut connection, &mut state, &reply).unwrap());
            assert!(state.pending_audits.is_empty());
            let open = state
                .active
                .get(path)
                .is_some_and(|active| !active.cancelled);
            assert_eq!(open, kept, "{app_id} {descriptors}");
        }
    }

    #[test]
    fn invalid_app_identity_cannot_reach_the_download_grant_or_stop_the_service() {
        for (uid, app_id, malformed) in [
            (UI_UID, None, false),
            (UI_UID, Some("not-firefox"), false),
            (0, Some("firefox"), false),
            (UI_UID, Some("firefox"), false),
            (65537, Some("firefox"), false),
            (UI_UID, Some("firefox"), true),
        ] {
            let (service_stream, mut caller_stream) = UnixStream::pair().unwrap();
            caller_stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut connection = Connection {
                stream: service_stream,
                serial: 50,
                unique: Some(":1.10".into()),
                until: None,
                setup_events: Vec::new(),
            };
            let mut state = service_state();
            state.pending.insert(41, pending_open(":1.9", "denied"));
            let reply = if malformed {
                malformed_credentials_reply(41)
            } else {
                credentials_reply(41, uid, app_id)
            };
            let (reply, _) = message::decode(&reply, 0).unwrap();
            let (events, _) = mpsc::sync_channel(MAX_QUEUED_SERVICE_EVENTS);
            assert!(consume_identity_reply(&mut connection, &mut state, &events, &reply).unwrap());
            let IncomingFrame::Message(error) = read_frame(&mut caller_stream).unwrap() else {
                panic!("identity refusal was not a complete frame");
            };
            let (error, _) = message::decode(&error, 0).unwrap();
            assert_eq!(
                error.fields.error_name,
                Some("org.freedesktop.portal.Error.NotAllowed")
            );
            assert!(state.pending.is_empty());
            assert!(state.active.is_empty());
            assert_eq!(state.handles.len(), 0);
        }
    }

    /// Firefox takes URIs from its Downloads grant and td-web descriptors
    /// from the home view, each only as itself: Firefox asking for
    /// descriptors, or td-web for URIs, is refused before any Request; a
    /// missing view refuses td-web as a revoked grant refuses Firefox.
    #[test]
    fn td_web_alone_takes_descriptors_and_firefox_uris_alone() {
        let only =
            "FileChooser admits only the authenticated Firefox grant and td-web's descriptors";
        for (uid, app_id, descriptors, refusal) in [
            (65536, "firefox", true, only),
            (65540, "web", false, only),
            (65540, "web", true, "FileChooser home view is unavailable"),
            (
                65536,
                "firefox",
                false,
                "FileChooser Downloads grant is unavailable",
            ),
        ] {
            // Roots the test names, neither there.
            let dir = crate::temp_dir::TempDir::new("td-portal-roots").unwrap();
            let roots = ChooserRoots {
                downloads: (dir.path().join("Downloads"), PathBuf::from("/home/td/x")),
                home: dir.path().join("home"),
            };
            let (service_stream, mut caller_stream) = UnixStream::pair().unwrap();
            caller_stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut connection = Connection {
                stream: service_stream,
                serial: 50,
                unique: Some(":1.10".into()),
                until: None,
                setup_events: Vec::new(),
            };
            let mut state = service_state();
            state.roots = roots;
            let mut pending = pending_open(":1.9", "chosen");
            pending.descriptors = descriptors;
            state.pending.insert(41, pending);
            let reply = credentials_reply(41, uid, Some(app_id));
            let (reply, _) = message::decode(&reply, 0).unwrap();
            let (events, _) = mpsc::sync_channel(MAX_QUEUED_SERVICE_EVENTS);
            assert!(consume_identity_reply(&mut connection, &mut state, &events, &reply).unwrap());
            let IncomingFrame::Message(error) = read_frame(&mut caller_stream).unwrap() else {
                panic!("a refusal frame");
            };
            let (error, _) = message::decode(&error, 0).unwrap();
            assert_eq!(
                error.args(),
                [Value::Str(refusal)],
                "{app_id} {descriptors}"
            );
            assert!(state.active.is_empty() && state.handles.len() == 0);
        }
    }

    /// td-web's chosen files go each as its own signal carrying its one
    /// read-only descriptor, in the order chosen, its name beside it, then
    /// the Response 0 with their count and no URI; one that cannot be
    /// opened answers 2 with no descriptor sent, and a cancel 1.
    #[test]
    fn chosen_files_go_one_descriptor_a_signal_before_the_response() {
        use std::io::Read as _;
        let dir = crate::temp_dir::TempDir::new("td-portal-chosen").unwrap();
        let root = dir.path();
        fs::write(root.join("a.txt"), b"one").unwrap();
        fs::write(root.join("b c.txt"), b"two").unwrap();
        let uri = |name: &str| file_chooser::file_uri(&root.join(name)).unwrap();
        let path = "/org/freedesktop/portal/desktop/request/1_9/chosen";
        let active = ActiveDialog {
            owner: ":1.9".into(),
            endian: Endian::Little,
            cancel: None,
            presented: true,
            cancelled: false,
            filter: None,
            descriptors: true,
        };
        let deliver = |outcome| {
            let (service_stream, caller_stream) = UnixStream::pair().unwrap();
            caller_stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut connection = Connection {
                stream: service_stream,
                serial: 50,
                unique: Some(":1.10".into()),
                until: None,
                setup_events: Vec::new(),
            };
            deliver_chosen(&mut connection, path, &active, outcome, root).unwrap();
            drop(connection);
            let mut reader = secret::DescriptorReader::new(caller_stream);
            let mut frames = Vec::new();
            while let Ok(frame) = read_frame(&mut reader) {
                frames.push(reader.finish(frame).unwrap());
            }
            frames
        };
        let response = |frame: &IncomingFrame| {
            let IncomingFrame::Message(bytes) = frame else {
                panic!("the Response carries no descriptor");
            };
            let (message, _) = message::decode(bytes, 0).unwrap();
            assert_eq!(message.fields.member, Some("Response"));
            assert_eq!(message.fields.destination, Some(":1.9"));
            let code = match message.args().first() {
                Some(Value::Uint32(code)) => *code,
                other => panic!("{other:?}"),
            };
            (code, String::from_utf8_lossy(bytes).into_owned())
        };
        let frames = deliver(Ok(file_chooser::Outcome::Accepted(vec![
            uri("b c.txt"),
            uri("a.txt"),
        ])));
        assert_eq!(frames.len(), 3);
        for (index, (frame, (name, text))) in frames
            .iter()
            .zip([("b c.txt", "two"), ("a.txt", "one")])
            .enumerate()
        {
            let IncomingFrame::Descriptors {
                bytes,
                count,
                files,
            } = frame
            else {
                panic!("a chosen file's signal carries its descriptor");
            };
            assert_eq!((*count, files.len()), (1, 1));
            let (signal, _) = message::decode(bytes, 1).unwrap();
            assert_eq!(signal.kind, MessageType::Signal);
            assert_eq!(signal.fields.path, Some(path));
            assert_eq!(signal.fields.interface, Some(CHOSEN_INTERFACE));
            assert_eq!(signal.fields.member, Some(CHOSEN_MEMBER));
            assert_eq!(signal.fields.destination, Some(":1.9"));
            assert_eq!(
                signal.args(),
                [
                    Value::Uint32(index as u32),
                    Value::Str(name),
                    Value::UnixFd(0)
                ]
            );
            let mut read = String::new();
            (&files[0]).read_to_string(&mut read).unwrap();
            assert_eq!(read, text);
        }
        let accepted = response(&frames[2]);
        assert!(accepted.0 == 0 && accepted.1.contains("td.files"));
        assert!(!accepted.1.contains("uris") && !accepted.1.contains("a.txt"));
        let frames = deliver(Ok(file_chooser::Outcome::Accepted(vec![
            uri("a.txt"),
            uri("gone.txt"),
        ])));
        assert_eq!(frames.len(), 1, "nothing sent before the refusal");
        assert_eq!(response(&frames[0]).0, 2);
        let frames = deliver(Ok(file_chooser::Outcome::Cancelled));
        assert_eq!(frames.len(), 1);
        assert_eq!(response(&frames[0]).0, 1);
    }

    #[test]
    fn cancelled_connecting_worker_refuses_an_authenticated_second_dialog() {
        let (service_stream, mut caller_stream) = UnixStream::pair().unwrap();
        caller_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut connection = Connection {
            stream: service_stream,
            serial: 50,
            unique: Some(":1.10".into()),
            until: None,
            setup_events: Vec::new(),
        };
        let mut state = service_state();
        state.pending.insert(41, pending_open(":1.9", "second"));
        let first = "/org/freedesktop/portal/desktop/request/1_8/first";
        state.active.insert(
            first.into(),
            ActiveDialog {
                owner: ":1.8".into(),
                endian: Endian::Little,
                cancel: None,
                presented: true,
                cancelled: false,
                filter: None,
                descriptors: false,
            },
        );
        cancel_dialog(&mut state, first).unwrap();
        assert!(state.active.get(first).unwrap().cancelled);
        let reply = credentials_reply(41, 65536, Some("firefox"));
        let (reply, _) = message::decode(&reply, 0).unwrap();
        let (events, _) = mpsc::sync_channel(MAX_QUEUED_SERVICE_EVENTS);
        assert!(consume_identity_reply(&mut connection, &mut state, &events, &reply).unwrap());
        let IncomingFrame::Message(error) = read_frame(&mut caller_stream).unwrap() else {
            panic!("active-dialog refusal was not a complete frame");
        };
        let (error, _) = message::decode(&error, 0).unwrap();
        assert_eq!(
            error.fields.error_name,
            Some("org.freedesktop.DBus.Error.LimitsExceeded")
        );
        assert!(state.pending.is_empty());
        assert_eq!(state.active.len(), MAX_ACTIVE_FILE_CHOOSERS);
        assert_eq!(state.handles.len(), 0);
    }

    #[test]
    fn cancelling_a_dialog_closes_its_worker_connection() {
        let path = "/org/freedesktop/portal/desktop/request/1_9/cancel";
        let (service_stream, mut worker_stream) = UnixStream::pair().unwrap();
        worker_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut state = service_state();
        state.active.insert(
            path.into(),
            ActiveDialog {
                owner: ":1.9".into(),
                endian: Endian::Little,
                cancel: Some(service_stream),
                presented: true,
                cancelled: false,
                filter: None,
                descriptors: false,
            },
        );
        cancel_dialog(&mut state, path).unwrap();
        assert_eq!(state.active.len(), 1);
        assert!(state.active.get(path).unwrap().cancelled);
        let mut byte = [0_u8; 1];
        assert_eq!(worker_stream.read(&mut byte).unwrap(), 0);
    }

    #[test]
    fn active_owner_audit_retires_and_cancels_a_departed_caller() {
        let (service_stream, mut broker_stream) = UnixStream::pair().unwrap();
        broker_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut connection = Connection {
            stream: service_stream,
            serial: 50,
            unique: Some(":1.10".into()),
            until: None,
            setup_events: Vec::new(),
        };
        let mut state = service_state();
        let path = state
            .handles
            .reserve(HandleKind::Request, ":1.9", "audited")
            .unwrap();
        let (cancel_stream, mut worker_stream) = UnixStream::pair().unwrap();
        worker_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        state.active.insert(
            path.clone(),
            ActiveDialog {
                owner: ":1.9".into(),
                endian: Endian::Little,
                cancel: Some(cancel_stream),
                presented: true,
                cancelled: false,
                filter: None,
                descriptors: false,
            },
        );
        begin_active_audit(&mut connection, &mut state).unwrap();
        let IncomingFrame::Message(query) = read_frame(&mut broker_stream).unwrap() else {
            panic!("owner audit was not a complete frame");
        };
        let (query, _) = message::decode(&query, 0).unwrap();
        assert_eq!(query.fields.member, Some("GetConnectionCredentials"));
        assert_eq!(query.args(), vec![Value::Str(":1.9")]);
        assert_eq!(state.pending_audits.get(&51), Some(&path));

        let error = message::Builder::error(
            Endian::Little,
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            51,
        )
        .sender(BUS_NAME)
        .destination(":1.10")
        .serial(90)
        .encode()
        .unwrap();
        let (error, _) = message::decode(&error, 0).unwrap();
        assert!(consume_active_audit_reply(&mut connection, &mut state, &error).unwrap());
        let IncomingFrame::Message(response) = read_frame(&mut broker_stream).unwrap() else {
            panic!("lost-owner response was not a complete frame");
        };
        let (response, _) = message::decode(&response, 0).unwrap();
        assert_eq!(response.fields.path, Some(path.as_str()));
        assert_eq!(response.fields.destination, Some(":1.9"));
        assert_eq!(response.args().first(), Some(&Value::Uint32(2)));
        assert!(state.pending_audits.is_empty());
        assert_eq!(state.handles.len(), 0);
        assert!(state.active.get(&path).unwrap().cancelled);
        let mut byte = [0_u8; 1];
        assert_eq!(worker_stream.read(&mut byte).unwrap(), 0);
    }

    #[test]
    fn accepted_file_chooser_response_is_directed_and_carries_guest_uris() {
        let path = "/org/freedesktop/portal/desktop/request/1_9/pick";
        let filter = file_chooser::FileFilter::all_files("All Files", "*").unwrap();
        assert_eq!(
            file_chooser_response_code(&Ok(file_chooser::Outcome::Accepted(Vec::new()))),
            0
        );
        assert_eq!(
            file_chooser_response_code(&Ok(file_chooser::Outcome::Cancelled)),
            1
        );
        assert_eq!(
            file_chooser_completion_record(path, 1),
            format!("TD-PORTAL-FILE-CHOOSER-COMPLETED path={path} response=1")
        );
        let (cancelled, cancelled_record) = file_chooser_completion(
            Endian::Little,
            70,
            path,
            ":1.9",
            &Ok(file_chooser::Outcome::Cancelled),
            None,
        )
        .unwrap();
        let (cancelled, _) = message::decode(&cancelled, 0).unwrap();
        assert_eq!(cancelled.args().first(), Some(&Value::Uint32(1)));
        assert_eq!(
            cancelled_record,
            format!("TD-PORTAL-FILE-CHOOSER-COMPLETED path={path} response=1")
        );
        assert_eq!(
            file_chooser_response_code(&Ok(file_chooser::Outcome::Pending)),
            2
        );
        assert_eq!(file_chooser_response_code(&Err("failed".into())), 2);
        let bytes = file_chooser_response(
            Endian::Little,
            71,
            path,
            ":1.9",
            &Ok(file_chooser::Outcome::Accepted(vec![
                "file:///home/td/Downloads/report.txt".into(),
            ])),
            Some(&filter),
        )
        .unwrap();
        let (response, _) = message::decode(&bytes, 0).unwrap();
        assert_eq!(response.kind, MessageType::Signal);
        assert_eq!(response.fields.destination, Some(":1.9"));
        assert_eq!(response.fields.path, Some(path));
        let [Value::Uint32(0), Value::Array(results)] = response.args() else {
            panic!("accepted response has the wrong shape");
        };
        let entries = results.values(2).unwrap();
        let pair = entries[0].as_seq().unwrap().values(2).unwrap();
        assert_eq!(pair[0], Value::Str("uris"));
        let Value::Variant(uris) = pair[1] else {
            panic!("uris result is not a variant");
        };
        let values = uris.values(1).unwrap();
        let Value::Array(uris) = values[0] else {
            panic!("uris result is not an array");
        };
        assert_eq!(
            uris.values(1).unwrap(),
            vec![Value::Str("file:///home/td/Downloads/report.txt")]
        );
        let pair = entries[1].as_seq().unwrap().values(2).unwrap();
        assert_eq!(pair[0], Value::Str("current_filter"));
        let Value::Variant(current) = pair[1] else {
            panic!("current_filter result is not a variant");
        };
        let values = current.values(1).unwrap();
        let Value::Struct(current) = values[0] else {
            panic!("current_filter result is not a structure");
        };
        let fields = current.values(2).unwrap();
        assert_eq!(fields[0], Value::Str("All Files"));
        let Value::Array(rules) = fields[1] else {
            panic!("current_filter rules are not an array");
        };
        let rules = rules.values(1).unwrap();
        let Value::Struct(rule) = rules[0] else {
            panic!("current_filter rule is not a structure");
        };
        assert_eq!(
            rule.values(2).unwrap(),
            vec![Value::Uint32(0), Value::Str("*")]
        );
    }

    #[test]
    fn pre_presentation_completion_preserves_the_worker_diagnostic() {
        let failure = require_presented_outcome(false, Err("registry mismatch".into()));
        assert_eq!(failure.unwrap_err(), "registry mismatch");
        let success = require_presented_outcome(
            false,
            Ok(file_chooser::Outcome::Accepted(vec![
                "file:///home/td/Downloads/report.txt".into(),
            ])),
        );
        assert_eq!(
            success.unwrap_err(),
            "FileChooser completed before a presented modal frame"
        );
    }

    #[test]
    fn the_supervisor_execs_one_literal_direct_child() {
        let paths = Paths {
            bus: PathBuf::from("/run/user/1000/bus"),
            settings: PathBuf::from("/etc/td-portal-settings"),
            token: None,
        };
        let args = child_argv(&paths, "00112233445566778899aabbccddeeff");
        assert_eq!(PORTAL_LOGIN, "/bin/td-login");
        assert_eq!(
            args,
            strings(&[
                "exec-service-as",
                "tdp1000",
                "--",
                "/bin/td-portal",
                "run",
                "--bus",
                "/run/user/1000/bus",
                "--settings",
                "/etc/td-portal-settings",
                "--activation-token",
                "00112233445566778899aabbccddeeff",
            ])
            .into_iter()
            .map(OsString::from)
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn read_all_returns_the_exact_session_settings() {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        let bytes = call(SETTINGS_INTERFACE, "ReadAll", "as", |writer| {
            writer.array("s", |writer| {
                writer.string(APPEARANCE)?;
                writer.string(GNOME_INTERFACE)
            })
        });
        let (request, _) = message::decode(&bytes, 0).unwrap();
        let reply = dispatch_one(&request, &settings, 10);
        let (reply, _) = message::decode(&reply, 0).unwrap();
        assert_eq!(reply.kind, MessageType::MethodReturn);
        assert_eq!(reply.fields.reply_serial, Some(7));
        assert_eq!(reply.fields.destination, Some(":1.9"));
        assert_eq!(reply.fields.signature, Some("a{sa{sv}}"));
        assert_eq!(reply.body_bytes(), expected_read_all(&settings).unwrap());
    }

    #[test]
    fn properties_get_returns_version_one_inside_a_variant() {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        let bytes = call(PROPERTIES_INTERFACE, "Get", "ss", |writer| {
            writer.string(SETTINGS_INTERFACE)?;
            writer.string("version")
        });
        let (request, _) = message::decode(&bytes, 0).unwrap();
        let reply = dispatch_one(&request, &settings, 11);
        let (reply, _) = message::decode(&reply, 0).unwrap();
        assert_eq!(reply.fields.signature, Some("v"));
        assert_eq!(reply.body_bytes(), expected_version().unwrap());
    }

    #[test]
    fn file_chooser_publishes_version_three() {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        let bytes = call(PROPERTIES_INTERFACE, "Get", "ss", |writer| {
            writer.string(FILE_CHOOSER_INTERFACE)?;
            writer.string("version")
        });
        let (request, _) = message::decode(&bytes, 0).unwrap();
        let reply = dispatch_one(&request, &settings, 12);
        let (reply, _) = message::decode(&reply, 0).unwrap();
        let [Value::Variant(version)] = reply.args() else {
            panic!("FileChooser version is not a variant");
        };
        assert_eq!(version.values(1).unwrap(), vec![Value::Uint32(3)]);
    }

    #[test]
    fn properties_refuse_an_ambiguous_empty_interface_and_are_read_only() {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        let get = call(PROPERTIES_INTERFACE, "Get", "ss", |writer| {
            writer.string("")?;
            writer.string("version")
        });
        let (request, _) = message::decode(&get, 0).unwrap();
        let reply = dispatch_one(&request, &settings, 12);
        let (reply, _) = message::decode(&reply, 0).unwrap();
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.UnknownInterface")
        );

        let background = call(PROPERTIES_INTERFACE, "Get", "ss", |writer| {
            writer.string(BACKGROUND_INTERFACE)?;
            writer.string("version")
        });
        let (request, _) = message::decode(&background, 0).unwrap();
        let reply = dispatch_one(&request, &settings, 13);
        let (reply, _) = message::decode(&reply, 0).unwrap();
        assert_eq!(reply.body_bytes(), expected_version().unwrap());

        let get_all = call(PROPERTIES_INTERFACE, "GetAll", "s", |writer| {
            writer.string(PEER_INTERFACE)
        });
        let (request, _) = message::decode(&get_all, 0).unwrap();
        let reply = dispatch_one(&request, &settings, 14);
        let (reply, _) = message::decode(&reply, 0).unwrap();
        assert_eq!(reply.fields.signature, Some("a{sv}"));
        let values = reply
            .args()
            .first()
            .and_then(Value::as_seq)
            .unwrap()
            .values(1)
            .unwrap();
        assert!(values.is_empty());

        let set = call(PROPERTIES_INTERFACE, "Set", "ssv", |writer| {
            writer.string(SETTINGS_INTERFACE)?;
            writer.string("version")?;
            writer.variant("u", |writer| {
                writer.uint32(2);
                Ok(())
            })
        });
        let (request, _) = message::decode(&set, 0).unwrap();
        let reply = dispatch_one(&request, &settings, 15);
        let (reply, _) = message::decode(&reply, 0).unwrap();
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.PropertyReadOnly")
        );
    }

    #[test]
    fn background_exports_before_reply_then_directs_an_exact_denial() {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        let bytes = call(
            BACKGROUND_INTERFACE,
            "RequestBackground",
            "sa{sv}",
            |writer| {
                writer.string("")?;
                writer.array("{sv}", |writer| {
                    writer.dict_entry(|writer| {
                        writer.string("handle_token")?;
                        writer.variant("s", |writer| writer.string("probe_7"))
                    })
                })
            },
        );
        let (request, _) = message::decode(&bytes, 0).unwrap();
        let mut handles = Handles::default();
        let mut serials = 19;
        let outbound = dispatch(&request, &settings, &mut handles, &mut serials).unwrap();
        let path = "/org/freedesktop/portal/desktop/request/1_9/probe_7";
        assert_eq!(handles.lookup(path, ":1.9"), Ok(HandleKind::Request));
        assert_eq!(outbound.retire.as_deref(), Some(path));
        assert_eq!(outbound.frames.len(), 2);

        let (reply, _) = message::decode(&outbound.frames[0], 0).unwrap();
        assert_eq!(reply.kind, MessageType::MethodReturn);
        assert_eq!(reply.fields.reply_serial, Some(7));
        assert_eq!(reply.fields.destination, Some(":1.9"));
        assert_eq!(reply.args(), vec![Value::ObjectPath(path)]);

        let (response, _) = message::decode(&outbound.frames[1], 0).unwrap();
        assert_eq!(response.kind, MessageType::Signal);
        assert_eq!(response.fields.path, Some(path));
        assert_eq!(response.fields.interface, Some(handles::REQUEST_INTERFACE));
        assert_eq!(response.fields.member, Some("Response"));
        assert_eq!(response.fields.destination, Some(":1.9"));
        assert_eq!(response.fields.signature, Some("ua{sv}"));
        assert_eq!(response.body_bytes(), BACKGROUND_DENIAL_BODY);

        assert!(handles.retire(path));
        assert_eq!(handles.lookup(path, ":1.9"), Err(LookupError::Missing));
    }

    #[test]
    fn background_options_are_bounded_and_an_absent_token_is_deterministic() {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        let too_many = call(
            BACKGROUND_INTERFACE,
            "RequestBackground",
            "sa{sv}",
            |writer| {
                writer.string("")?;
                writer.array("{sv}", |writer| {
                    for _ in 0..=MAX_PORTAL_OPTIONS {
                        writer.dict_entry(|writer| {
                            writer.string("unknown")?;
                            writer.variant("b", |writer| {
                                writer.bool(false);
                                Ok(())
                            })?;
                            Ok(())
                        })?;
                    }
                    Ok(())
                })
            },
        );
        let (too_many, _) = message::decode(&too_many, 0).unwrap();
        let mut handles = Handles::default();
        let mut serials = 40;
        let refusal = dispatch(&too_many, &settings, &mut handles, &mut serials).unwrap();
        let (refusal, _) = message::decode(&refusal.frames[0], 0).unwrap();
        assert_eq!(
            refusal.fields.error_name,
            Some("org.freedesktop.DBus.Error.InvalidArgs")
        );
        assert_eq!(handles.len(), 0);

        let no_token = call(
            BACKGROUND_INTERFACE,
            "RequestBackground",
            "sa{sv}",
            |writer| {
                writer.string("")?;
                writer.array("{sv}", |_| Ok(()))
            },
        );
        let (no_token, _) = message::decode(&no_token, 0).unwrap();
        let outbound = dispatch(&no_token, &settings, &mut handles, &mut serials).unwrap();
        assert_eq!(
            outbound.retire.as_deref(),
            Some("/org/freedesktop/portal/desktop/request/1_9/td_7")
        );
    }

    #[test]
    fn a_no_reply_background_call_still_completes_its_known_request() {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        let bytes = message::Builder::method_call(
            Endian::Little,
            PORTAL_PATH,
            Some(BACKGROUND_INTERFACE),
            "RequestBackground",
        )
        .destination(PORTAL_NAME)
        .sender(":1.9")
        .flags(message::FLAG_NO_REPLY_EXPECTED)
        .serial(8)
        .body("sa{sv}", |writer| {
            writer.string("")?;
            writer.array("{sv}", |writer| {
                writer.dict_entry(|writer| {
                    writer.string("handle_token")?;
                    writer.variant("s", |writer| writer.string("silent"))
                })
            })
        })
        .unwrap()
        .encode()
        .unwrap();
        let (request, _) = message::decode(&bytes, 0).unwrap();
        let mut handles = Handles::default();
        let mut serials = 50;
        let outbound = dispatch(&request, &settings, &mut handles, &mut serials).unwrap();
        assert_eq!(outbound.frames.len(), 1);
        let (response, _) = message::decode(&outbound.frames[0], 0).unwrap();
        assert_eq!(response.kind, MessageType::Signal);
        assert_eq!(response.fields.member, Some("Response"));
        assert_eq!(
            outbound.retire.as_deref(),
            Some("/org/freedesktop/portal/desktop/request/1_9/silent")
        );
    }

    #[test]
    fn request_close_is_owner_only_and_emits_no_response() {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        let mut handles = Handles::default();
        let path = handles
            .reserve(HandleKind::Request, ":1.9", "pending")
            .unwrap();
        let foreign = call_at(
            &path,
            ":1.8",
            handles::REQUEST_INTERFACE,
            "Close",
            "",
            |_| Ok(()),
        );
        let (foreign, _) = message::decode(&foreign, 0).unwrap();
        let mut serials = 20;
        let refusal = dispatch(&foreign, &settings, &mut handles, &mut serials).unwrap();
        assert!(refusal.retire.is_none());
        let (refusal, _) = message::decode(&refusal.frames[0], 0).unwrap();
        assert_eq!(
            refusal.fields.error_name,
            Some("org.freedesktop.DBus.Error.UnknownObject")
        );

        let absent = call_at(
            "/org/freedesktop/portal/desktop/request/1_9/absent",
            ":1.8",
            handles::REQUEST_INTERFACE,
            "Close",
            "",
            |_| Ok(()),
        );
        let (absent, _) = message::decode(&absent, 0).unwrap();
        let absent = dispatch(&absent, &settings, &mut handles, &mut serials).unwrap();
        let (absent, _) = message::decode(&absent.frames[0], 0).unwrap();
        assert_eq!(refusal.fields.error_name, absent.fields.error_name);

        let close = call_at(
            &path,
            ":1.9",
            handles::REQUEST_INTERFACE,
            "Close",
            "",
            |_| Ok(()),
        );
        let (close, _) = message::decode(&close, 0).unwrap();
        let closed = dispatch(&close, &settings, &mut handles, &mut serials).unwrap();
        assert_eq!(closed.frames.len(), 1);
        let (reply, _) = message::decode(&closed.frames[0], 0).unwrap();
        assert_eq!(reply.kind, MessageType::MethodReturn);
        assert_eq!(closed.retire.as_deref(), Some(path.as_str()));
        assert_eq!(handles.lookup(&path, ":1.9"), Ok(HandleKind::Request));
        assert!(handles.retire(&path));
    }

    #[test]
    fn session_close_replies_without_closed_and_retires() {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        let mut handles = Handles::default();
        let path = handles
            .reserve(HandleKind::Session, ":1.9", "shortcuts")
            .unwrap();
        let get = call_at(&path, ":1.9", PROPERTIES_INTERFACE, "Get", "ss", |writer| {
            writer.string(handles::SESSION_INTERFACE)?;
            writer.string("version")
        });
        let (get, _) = message::decode(&get, 0).unwrap();
        let mut serials = 30;
        let property = dispatch(&get, &settings, &mut handles, &mut serials).unwrap();
        let (property, _) = message::decode(&property.frames[0], 0).unwrap();
        assert_eq!(property.body_bytes(), expected_version().unwrap());

        let introspect = call_at(
            &path,
            ":1.9",
            INTROSPECT_INTERFACE,
            "Introspect",
            "",
            |_| Ok(()),
        );
        let (introspect, _) = message::decode(&introspect, 0).unwrap();
        let answer = dispatch(&introspect, &settings, &mut handles, &mut serials).unwrap();
        let (answer, _) = message::decode(&answer.frames[0], 0).unwrap();
        assert!(answer
            .args()
            .first()
            .and_then(Value::as_str)
            .unwrap()
            .contains(handles::SESSION_INTERFACE));

        let close = call_at(
            &path,
            ":1.9",
            handles::SESSION_INTERFACE,
            "Close",
            "",
            |_| Ok(()),
        );
        let (close, _) = message::decode(&close, 0).unwrap();
        let outbound = dispatch(&close, &settings, &mut handles, &mut serials).unwrap();
        assert_eq!(outbound.frames.len(), 1);
        let (reply, _) = message::decode(&outbound.frames[0], 0).unwrap();
        assert_eq!(reply.kind, MessageType::MethodReturn);
        assert_eq!(outbound.retire.as_deref(), Some(path.as_str()));
        assert_eq!(handles.lookup(&path, ":1.9"), Ok(HandleKind::Session));
    }

    #[test]
    fn handle_properties_accept_empty_and_empty_standard_interfaces() {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        let mut handles = Handles::default();
        let path = handles
            .reserve(HandleKind::Session, ":1.9", "properties")
            .unwrap();
        let mut serials = 50;

        let get = call_at(&path, ":1.9", PROPERTIES_INTERFACE, "Get", "ss", |writer| {
            writer.string("")?;
            writer.string("version")
        });
        let (get, _) = message::decode(&get, 0).unwrap();
        let get = dispatch(&get, &settings, &mut handles, &mut serials).unwrap();
        let (get, _) = message::decode(&get.frames[0], 0).unwrap();
        assert_eq!(get.body_bytes(), expected_version().unwrap());

        let get_all = call_at(
            &path,
            ":1.9",
            PROPERTIES_INTERFACE,
            "GetAll",
            "s",
            |writer| writer.string(PROPERTIES_INTERFACE),
        );
        let (get_all, _) = message::decode(&get_all, 0).unwrap();
        let get_all = dispatch(&get_all, &settings, &mut handles, &mut serials).unwrap();
        let (get_all, _) = message::decode(&get_all.frames[0], 0).unwrap();
        assert_eq!(get_all.fields.signature, Some("a{sv}"));
        assert!(get_all
            .args()
            .first()
            .and_then(Value::as_seq)
            .unwrap()
            .values(1)
            .unwrap()
            .is_empty());

        let set = call_at(
            &path,
            ":1.9",
            PROPERTIES_INTERFACE,
            "Set",
            "ssv",
            |writer| {
                writer.string("")?;
                writer.string("version")?;
                writer.variant("u", |writer| {
                    writer.uint32(2);
                    Ok(())
                })
            },
        );
        let (set, _) = message::decode(&set, 0).unwrap();
        let set = dispatch(&set, &settings, &mut handles, &mut serials).unwrap();
        let (set, _) = message::decode(&set.frames[0], 0).unwrap();
        assert_eq!(
            set.fields.error_name,
            Some("org.freedesktop.DBus.Error.PropertyReadOnly")
        );
    }

    #[test]
    fn portal_initiated_session_closed_is_directed() {
        let path = "/org/freedesktop/portal/desktop/session/1_9/shortcuts";
        let bytes = session_closed(Endian::Little, 31, path, ":1.9").unwrap();
        let (closed, _) = message::decode(&bytes, 0).unwrap();
        assert_eq!(closed.kind, MessageType::Signal);
        assert_eq!(closed.fields.path, Some(path));
        assert_eq!(closed.fields.interface, Some(handles::SESSION_INTERFACE));
        assert_eq!(closed.fields.member, Some("Closed"));
        assert_eq!(closed.fields.destination, Some(":1.9"));
        assert_eq!(closed.fields.signature, Some("a{sv}"));
    }

    #[test]
    fn peer_ping_is_path_independent_without_revealing_handles() {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        let ping = call_at(
            "/org/example/Thing",
            ":1.8",
            PEER_INTERFACE,
            "Ping",
            "",
            |_| Ok(()),
        );
        let (ping, _) = message::decode(&ping, 0).unwrap();
        let reply = dispatch_one(&ping, &settings, 40);
        let (reply, _) = message::decode(&reply, 0).unwrap();
        assert_eq!(reply.kind, MessageType::MethodReturn);
        assert!(reply.body_bytes().is_empty());
    }

    #[test]
    fn owner_departure_removes_every_handle_without_output() {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        let mut handles = Handles::default();
        handles.reserve(HandleKind::Request, ":1.9", "one").unwrap();
        handles.reserve(HandleKind::Session, ":1.9", "two").unwrap();
        let signal =
            message::Builder::signal(Endian::Little, BUS_PATH, BUS_NAME, "NameOwnerChanged")
                .sender(BUS_NAME)
                .serial(50)
                .body("sss", |writer| {
                    writer.string(":1.9")?;
                    writer.string(":1.9")?;
                    writer.string("")
                })
                .unwrap()
                .encode()
                .unwrap();
        let (signal, _) = message::decode(&signal, 0).unwrap();
        let mut serials = 60;
        let outbound = dispatch(&signal, &settings, &mut handles, &mut serials).unwrap();
        assert!(outbound.frames.is_empty());
        assert_eq!(handles.len(), 0);
        assert_eq!(serials, 60);
    }

    #[test]
    fn a_reply_expected_oversized_call_gets_an_error_before_the_next_call() {
        let payload = "x".repeat(MAX_PORTAL_FRAME);
        let oversized = call(SETTINGS_INTERFACE, "ReadAll", "s", |writer| {
            writer.string(&payload)
        });
        assert!(oversized.len() > MAX_PORTAL_FRAME);
        let ping = call(PEER_INTERFACE, "Ping", "", |_| Ok(()));
        let mut stream = oversized;
        stream.extend_from_slice(&ping);
        let mut cursor = io::Cursor::new(stream);
        let IncomingFrame::Oversized {
            total,
            call: Some(rejected),
        } = read_service_frame(&mut cursor).unwrap()
        else {
            panic!("the oversized call was not retained for an error reply");
        };
        assert!(total > MAX_PORTAL_FRAME);
        assert_eq!(rejected.serial, 7);
        assert_eq!(rejected.sender, ":1.9");
        let error = method_error(
            rejected.endian,
            20,
            rejected.serial,
            &rejected.sender,
            "org.freedesktop.DBus.Error.LimitsExceeded",
            "the call is over the portal's decoded-frame ceiling",
        )
        .unwrap();
        let (error, _) = message::decode(&error, 0).unwrap();
        assert_eq!(
            error.fields.error_name,
            Some("org.freedesktop.DBus.Error.LimitsExceeded")
        );
        assert_eq!(error.fields.reply_serial, Some(7));
        assert_eq!(error.fields.destination, Some(":1.9"));
        let IncomingFrame::Message(next) = read_service_frame(&mut cursor).unwrap() else {
            panic!("the legal call after an oversized call went missing");
        };
        assert_eq!(next, ping);
        assert_eq!(cursor.position(), cursor.get_ref().len() as u64);
    }

    #[test]
    fn a_no_reply_oversized_call_is_drained_without_an_answer() {
        let payload = "x".repeat(MAX_PORTAL_FRAME);
        let oversized = message::Builder::method_call(
            Endian::Little,
            PORTAL_PATH,
            Some(SETTINGS_INTERFACE),
            "ReadAll",
        )
        .destination(PORTAL_NAME)
        .sender(":1.9")
        .flags(message::FLAG_NO_REPLY_EXPECTED)
        .serial(7)
        .body("s", |writer| writer.string(&payload))
        .unwrap()
        .encode()
        .unwrap();
        assert!(oversized.len() > MAX_PORTAL_FRAME);
        let ping = call(PEER_INTERFACE, "Ping", "", |_| Ok(()));
        let mut stream = oversized;
        stream.extend_from_slice(&ping);
        let mut cursor = io::Cursor::new(stream);
        let IncomingFrame::Message(next) = read_service_frame(&mut cursor).unwrap() else {
            panic!("a no-reply oversized call was retained for an answer");
        };
        assert_eq!(next, ping);
        assert_eq!(cursor.position(), cursor.get_ref().len() as u64);
    }

    #[test]
    fn setup_event_ceiling_is_shared_across_setup_calls() {
        let (stream, mut broker) = UnixStream::pair().unwrap();
        let mut connection = Connection {
            stream,
            serial: 0,
            unique: Some(":1.10".into()),
            until: Some(Instant::now() + Duration::from_secs(2)),
            setup_events: Vec::new(),
        };
        let ping = call(PEER_INTERFACE, "Ping", "", |_| Ok(()));
        let per_call = MAX_QUEUED_SERVICE_EVENTS / 3 + 1;
        assert!(per_call < MAX_UNRELATED_MESSAGES);
        for serial in 1..=3 {
            for _ in 0..per_call {
                broker.write_all(&ping).unwrap();
            }
            let reply = message::Builder::method_return(Endian::Little, serial)
                .sender(BUS_NAME)
                .destination(":1.10")
                .serial(20 + serial)
                .body("", |_| Ok(()))
                .unwrap()
                .encode()
                .unwrap();
            broker.write_all(&reply).unwrap();
        }
        subscribe_to_owner_departures(&mut connection).unwrap();
        subscribe_to_owner_departures(&mut connection).unwrap();
        let error = subscribe_to_owner_departures(&mut connection).unwrap_err();
        assert_eq!(error.to_string(), "too many portal events during setup");
        assert_eq!(connection.setup_events.len(), MAX_QUEUED_SERVICE_EVENTS);
    }

    /// A call whose descriptors a setup read closed is queued with its
    /// declared count and no files, to be refused once setup ends.
    #[test]
    fn a_descriptor_call_during_setup_is_queued_without_its_files() {
        let (stream, mut broker) = UnixStream::pair().unwrap();
        let mut connection = Connection {
            stream,
            serial: 0,
            unique: Some(":1.10".into()),
            until: Some(Instant::now() + Duration::from_secs(2)),
            setup_events: Vec::new(),
        };
        let open_file = message::Builder::method_call(
            Endian::Little,
            PORTAL_PATH,
            Some("org.freedesktop.portal.OpenURI"),
            "OpenFile",
        )
        .destination(PORTAL_NAME)
        .sender(":1.7")
        .serial(4)
        .unix_fds(1)
        .body("sha{sv}", |writer| {
            writer.string("")?;
            writer.unix_fd(0);
            writer.array("{sv}", |_| Ok(()))
        })
        .unwrap()
        .encode()
        .unwrap();
        broker.write_all(&open_file).unwrap();
        let reply = message::Builder::method_return(Endian::Little, 1)
            .sender(BUS_NAME)
            .destination(":1.10")
            .serial(20)
            .body("", |_| Ok(()))
            .unwrap()
            .encode()
            .unwrap();
        broker.write_all(&reply).unwrap();
        subscribe_to_owner_departures(&mut connection).unwrap();
        let [IncomingFrame::Descriptors {
            bytes,
            count,
            files,
        }] = connection.setup_events.as_slice()
        else {
            panic!("the descriptor call was not queued");
        };
        assert_eq!((bytes, *count, files.len()), (&open_file, 1, 0));
        assert_eq!(declared_descriptors(&reply), None);
    }

    #[test]
    fn calls_arriving_during_name_acquisition_and_subscription_are_served() {
        let (service_stream, mut broker) = UnixStream::pair().unwrap();
        broker
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        thread::scope(|scope| {
            let service = scope.spawn(move || {
                let mut connection = Connection {
                    stream: service_stream,
                    serial: 0,
                    unique: Some(":1.10".into()),
                    until: Some(Instant::now() + Duration::from_secs(2)),
                    setup_events: Vec::new(),
                };
                request_name(&mut connection).unwrap();
                subscribe_to_owner_departures(&mut connection).unwrap();
                connection.finish_setup().unwrap();
                serve(
                    &mut connection,
                    &Settings::parse(settings::DEFAULT_CONFIG).unwrap(),
                    service_state().application_policy.unwrap(),
                )
            });
            for (serial, member) in [(1, "RequestName"), (2, "AddMatch")] {
                let IncomingFrame::Message(request) = read_frame(&mut broker).unwrap() else {
                    panic!("missing setup request");
                };
                let (request, _) = message::decode(&request, 0).unwrap();
                assert_eq!(request.fields.member, Some(member));
                assert_eq!(request.serial, serial);
                let (interface, method, signature) = if serial == 1 {
                    (PEER_INTERFACE, "Ping", "")
                } else {
                    (SECRET_INTERFACE, "Retrieve", "s")
                };
                let call = message::Builder::method_call(
                    Endian::Little,
                    PORTAL_PATH,
                    Some(interface),
                    method,
                )
                .sender(":1.9")
                .destination(PORTAL_NAME)
                .serial(10 + serial)
                .body(signature, |writer| {
                    if serial == 2 {
                        writer.string("main")?;
                    }
                    Ok(())
                })
                .unwrap()
                .encode()
                .unwrap();
                broker.write_all(&call).unwrap();
                let reply = message::Builder::method_return(Endian::Little, serial)
                    .sender(BUS_NAME)
                    .destination(":1.10")
                    .serial(20 + serial)
                    .body(if serial == 1 { "u" } else { "" }, |writer| {
                        if serial == 1 {
                            writer.uint32(REQUEST_NAME_PRIMARY_OWNER);
                        }
                        Ok(())
                    })
                    .unwrap()
                    .encode()
                    .unwrap();
                broker.write_all(&reply).unwrap();
            }
            let IncomingFrame::Message(reply) = read_frame(&mut broker).unwrap() else {
                panic!("missing queued Ping reply");
            };
            let (reply, _) = message::decode(&reply, 0).unwrap();
            assert_eq!(reply.kind, MessageType::MethodReturn);
            assert_eq!(reply.fields.reply_serial, Some(11));
            assert_eq!(reply.fields.destination, Some(":1.9"));
            let IncomingFrame::Message(query) = read_frame(&mut broker).unwrap() else {
                panic!("missing queued Retrieve identity query");
            };
            let (query, _) = message::decode(&query, 0).unwrap();
            assert_eq!(query.fields.member, Some("GetConnectionCredentials"));
            assert_eq!(query.fields.destination, Some(BUS_NAME));
            assert_eq!(query.args(), vec![Value::Str(":1.9")]);
            broker
                .write_all(&credentials_reply(query.serial, 0, None))
                .unwrap();
            let IncomingFrame::Message(reply) = read_frame(&mut broker).unwrap() else {
                panic!("missing queued Retrieve refusal");
            };
            let (reply, _) = message::decode(&reply, 0).unwrap();
            assert_eq!(reply.kind, MessageType::Error);
            assert_eq!(reply.fields.reply_serial, Some(12));
            assert_eq!(reply.fields.destination, Some(":1.9"));
            assert_eq!(
                reply.fields.error_name,
                Some("org.freedesktop.portal.Error.NotAllowed")
            );
            drop(broker);
            assert!(service.join().unwrap().is_err());
        });
    }

    #[test]
    fn the_service_answers_an_oversized_call_and_keeps_serving() {
        let payload = "x".repeat(MAX_PORTAL_FRAME);
        let oversized = call(SETTINGS_INTERFACE, "ReadAll", "s", |writer| {
            writer.string(&payload)
        });
        let ping = call(PEER_INTERFACE, "Ping", "", |_| Ok(()));
        let (service_stream, mut client_stream) = UnixStream::pair().unwrap();
        client_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        thread::scope(|scope| {
            let service = scope.spawn(move || {
                let mut connection = Connection {
                    stream: service_stream,
                    serial: 19,
                    unique: Some(":1.10".into()),
                    until: None,
                    setup_events: Vec::new(),
                };
                serve(
                    &mut connection,
                    &settings,
                    service_state().application_policy.unwrap(),
                )
            });
            client_stream.write_all(&oversized).unwrap();
            client_stream.write_all(&ping).unwrap();

            let IncomingFrame::Message(error) = read_frame(&mut client_stream).unwrap() else {
                panic!("the service did not answer the oversized call");
            };
            let (error, _) = message::decode(&error, 0).unwrap();
            assert_eq!(
                error.fields.error_name,
                Some("org.freedesktop.DBus.Error.LimitsExceeded")
            );
            assert_eq!(error.fields.reply_serial, Some(7));
            assert_eq!(error.fields.destination, Some(":1.9"));

            let IncomingFrame::Message(reply) = read_frame(&mut client_stream).unwrap() else {
                panic!("the service stopped before answering the next call");
            };
            let (reply, _) = message::decode(&reply, 0).unwrap();
            assert_eq!(reply.kind, MessageType::MethodReturn);
            assert_eq!(reply.fields.reply_serial, Some(7));
            drop(client_stream);
            assert!(service.join().unwrap().is_err());
        });
    }

    #[test]
    fn ready_marker_is_derived_from_the_published_contract() {
        assert_eq!(
            READY_MARKER,
            format!(
                "TD-PORTAL-READY namespaces={NAMESPACE_COUNT} settings={} version={SETTINGS_VERSION}",
                settings::SETTING_COUNT
            )
        );
        assert_eq!(SETTINGS_VERSION, 1);
    }

    #[test]
    fn request_ready_marker_is_the_denied_background_contract() {
        assert_eq!(REQUEST_READY_MARKER, "TD-PORTAL-REQUEST-READY response=2");
    }

    #[test]
    fn unsupported_portals_are_absent_and_return_unknown_interface() {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        assert_eq!(
            UNKNOWN_INTERFACE_ERROR,
            "org.freedesktop.DBus.Error.UnknownInterface"
        );
        assert_eq!(
            UNKNOWN_INTERFACE_TEXT,
            "that portal interface is not published"
        );
        assert_eq!(
            UNKNOWN_METHOD_ERROR,
            "org.freedesktop.DBus.Error.UnknownMethod"
        );
        assert_eq!(UNKNOWN_METHOD_TEXT, "td-portal does not serve that method");
        assert_eq!(
            UNAVAILABLE_INTERFACES,
            [
                ("org.freedesktop.portal.ScreenCast", "CreateSession"),
                ("org.freedesktop.portal.RemoteDesktop", "CreateSession"),
                ("org.freedesktop.portal.Camera", "AccessCamera"),
                ("org.freedesktop.portal.Secret", "RetrieveSecret"),
                ("org.freedesktop.portal.Print", "Print"),
            ]
        );
        for (offset, (interface, member)) in UNAVAILABLE_INTERFACES.iter().enumerate() {
            assert!(!INTROSPECTION_XML.contains(interface));
            let bytes = call(PROPERTIES_INTERFACE, "Get", "ss", |writer| {
                writer.string(interface)?;
                writer.string("version")
            });
            let (request, _) = message::decode(&bytes, 0).unwrap();
            let reply = dispatch_one(&request, &settings, 20 + offset as u32);
            let (reply, _) = message::decode(&reply, 0).unwrap();
            assert_eq!(reply.kind, MessageType::Error);
            assert_eq!(reply.fields.error_name, Some(UNKNOWN_INTERFACE_ERROR));
            assert_eq!(reply.fields.signature, Some("s"));
            assert_eq!(reply.args(), vec![Value::Str(UNKNOWN_INTERFACE_TEXT)]);

            let bytes = call(PROPERTIES_INTERFACE, "GetAll", "s", |writer| {
                writer.string(interface)
            });
            let (request, _) = message::decode(&bytes, 0).unwrap();
            let reply = dispatch_one(&request, &settings, 40 + offset as u32);
            let (reply, _) = message::decode(&reply, 0).unwrap();
            assert_eq!(reply.kind, MessageType::Error);
            assert_eq!(reply.fields.error_name, Some(UNKNOWN_INTERFACE_ERROR));
            assert_eq!(reply.fields.signature, Some("s"));
            assert_eq!(reply.args(), vec![Value::Str(UNKNOWN_INTERFACE_TEXT)]);

            let bytes = call(interface, member, "", |_| Ok(()));
            let (request, _) = message::decode(&bytes, 0).unwrap();
            let reply = dispatch_one(&request, &settings, 60 + offset as u32);
            let (reply, _) = message::decode(&reply, 0).unwrap();
            assert_eq!(reply.kind, MessageType::Error);
            assert_eq!(reply.fields.error_name, Some(UNKNOWN_METHOD_ERROR));
            assert_eq!(reply.fields.signature, Some("s"));
            assert_eq!(reply.args(), vec![Value::Str(UNKNOWN_METHOD_TEXT)]);
        }
        assert_eq!(
            UNAVAILABLE_READY_MARKER,
            "TD-PORTAL-UNAVAILABLE-READY interfaces=5 error=UnknownInterface"
        );
    }

    fn scripted_remote_error(
        sender: &str,
        name: &str,
        signature: &str,
        fill: impl FnOnce(&mut Writer) -> Result<(), WireError>,
    ) -> (Connection, UnixStream) {
        let bytes = message::Builder::error(Endian::Little, name, 1)
            .sender(sender)
            .destination(":1.9")
            .serial(30)
            .body(signature, fill)
            .unwrap()
            .encode()
            .unwrap();
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        server_stream.write_all(&bytes).unwrap();
        (
            Connection {
                stream: client_stream,
                serial: 0,
                unique: Some(":1.9".into()),
                until: Some(Instant::now() + Duration::from_secs(2)),
                setup_events: Vec::new(),
            },
            server_stream,
        )
    }

    #[test]
    fn unavailable_probe_requires_the_complete_exact_error_body() {
        let interface = UNAVAILABLE_INTERFACES[0].0;
        let (mut exact, _server) =
            scripted_remote_error(":1.10", UNKNOWN_INTERFACE_ERROR, "s", |writer| {
                writer.string(UNKNOWN_INTERFACE_TEXT)
            });
        let outcome = unavailable_get_call(&mut exact, interface).unwrap();
        assert!(require_exact_remote_error(
            outcome,
            ":1.10",
            interface,
            "Properties.Get",
            UNKNOWN_INTERFACE_ERROR,
            UNKNOWN_INTERFACE_TEXT,
        )
        .is_ok());

        let (mut trailing, _server) =
            scripted_remote_error(":1.10", UNKNOWN_INTERFACE_ERROR, "ss", |writer| {
                writer.string(UNKNOWN_INTERFACE_TEXT)?;
                writer.string("unaccounted")
            });
        let outcome = unavailable_get_call(&mut trailing, interface).unwrap();
        assert!(require_exact_remote_error(
            outcome,
            ":1.10",
            interface,
            "Properties.Get",
            UNKNOWN_INTERFACE_ERROR,
            UNKNOWN_INTERFACE_TEXT,
        )
        .is_err());

        for (sender, name, text) in [
            (":1.11", UNKNOWN_INTERFACE_ERROR, UNKNOWN_INTERFACE_TEXT),
            (":1.10", UNKNOWN_METHOD_ERROR, UNKNOWN_INTERFACE_TEXT),
            (":1.10", UNKNOWN_INTERFACE_ERROR, "another refusal"),
        ] {
            let (mut wrong, _server) =
                scripted_remote_error(sender, name, "s", |writer| writer.string(text));
            let outcome = unavailable_get_call(&mut wrong, interface).unwrap();
            assert!(require_exact_remote_error(
                outcome,
                ":1.10",
                interface,
                "Properties.Get",
                UNKNOWN_INTERFACE_ERROR,
                UNKNOWN_INTERFACE_TEXT,
            )
            .is_err());
        }
    }

    #[test]
    fn peer_error_text_cannot_inject_a_trusted_console_line() {
        let interface = UNAVAILABLE_INTERFACES[0].0;
        let injected = format!("wrong\nportal-evidence: {UNAVAILABLE_READY_MARKER}");
        let (mut connection, _server) =
            scripted_remote_error(":1.10", UNKNOWN_INTERFACE_ERROR, "s", |writer| {
                writer.string(&injected)
            });
        let outcome = unavailable_get_call(&mut connection, interface).unwrap();
        let error = require_exact_remote_error(
            outcome,
            ":1.10",
            interface,
            "Properties.Get",
            UNKNOWN_INTERFACE_ERROR,
            UNKNOWN_INTERFACE_TEXT,
        )
        .unwrap_err();
        assert_eq!(error.lines().count(), 1);
        assert!(error.contains("wrong\\nportal-evidence:"));
        assert!(!error.contains(&format!("\nportal-evidence: {UNAVAILABLE_READY_MARKER}")));
    }

    #[test]
    fn the_probe_rejects_a_response_before_its_method_reply() {
        let path = "/org/freedesktop/portal/desktop/request/1_9/early";
        let bytes =
            message::Builder::signal(Endian::Little, path, handles::REQUEST_INTERFACE, "Response")
                .sender(":1.10")
                .destination(":1.9")
                .serial(4)
                .body("ua{sv}", |writer| write_background_response(writer, 2))
                .unwrap()
                .encode()
                .unwrap();
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        server_stream.write_all(&bytes).unwrap();
        let mut connection = Connection {
            stream: client_stream,
            serial: 0,
            unique: Some(":1.9".into()),
            until: Some(Instant::now() + Duration::from_secs(2)),
            setup_events: Vec::new(),
        };
        let error = connection
            .call_guarded(
                PORTAL_NAME,
                PORTAL_PATH,
                BACKGROUND_INTERFACE,
                "RequestBackground",
                CallGuard {
                    signature: "sa{sv}",
                    early_response_path: Some(path),
                },
                |writer| {
                    writer.string("")?;
                    writer.array("{sv}", |_| Ok(()))
                },
            )
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Request.Response arrived before its method reply"
        );
    }

    #[test]
    fn every_introspection_xml_declares_properties_changed_once() {
        const SIGNAL: &str = "<signal name=\"PropertiesChanged\">";
        for xml in [
            INTROSPECTION_XML,
            REQUEST_INTROSPECTION_XML,
            SESSION_INTROSPECTION_XML,
        ] {
            assert_eq!(xml.matches(SIGNAL).count(), 1, "{xml}");
        }
    }

    #[test]
    fn historic_read_wraps_the_concrete_setting_in_a_second_variant() {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        let bytes = call(SETTINGS_INTERFACE, "Read", "ss", |writer| {
            writer.string(APPEARANCE)?;
            writer.string("color-scheme")
        });
        let (request, _) = message::decode(&bytes, 0).unwrap();
        let reply = dispatch_one(&request, &settings, 12);
        let (reply, _) = message::decode(&reply, 0).unwrap();
        assert_eq!(reply.fields.signature, Some("v"));
        let outer = reply.args();
        let inner = outer.first().and_then(Value::as_seq).unwrap();
        assert_eq!(inner.signature(), "v");
        let concrete = inner.values(1).unwrap();
        let value = concrete.first().and_then(Value::as_seq).unwrap();
        assert_eq!(value.signature(), "u");
        assert_eq!(value.values(1).unwrap(), vec![Value::Uint32(1)]);
    }

    #[test]
    fn bad_arguments_and_unknown_settings_are_answered() {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        let malformed = call(SETTINGS_INTERFACE, "ReadAll", "s", |writer| {
            writer.string(APPEARANCE)
        });
        let (request, _) = message::decode(&malformed, 0).unwrap();
        let reply = dispatch_one(&request, &settings, 12);
        let (reply, _) = message::decode(&reply, 0).unwrap();
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.InvalidArgs")
        );

        let absent = call(SETTINGS_INTERFACE, "Read", "ss", |writer| {
            writer.string(APPEARANCE)?;
            writer.string("not-there")
        });
        let (request, _) = message::decode(&absent, 0).unwrap();
        let reply = dispatch_one(&request, &settings, 13);
        let (reply, _) = message::decode(&reply, 0).unwrap();
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.portal.Error.NotFound")
        );
    }

    #[test]
    fn read_all_filter_count_is_a_replied_error_not_a_service_exit() {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        let oversized = call(SETTINGS_INTERFACE, "ReadAll", "as", |writer| {
            writer.array("s", |writer| {
                for _ in 0..=MAX_NAMESPACE_FILTERS {
                    writer.string(APPEARANCE)?;
                }
                Ok(())
            })
        });
        let (request, _) = message::decode(&oversized, 0).unwrap();
        let reply = dispatch_one(&request, &settings, 14);
        let (reply, _) = message::decode(&reply, 0).unwrap();
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.InvalidArgs")
        );
    }

    #[test]
    fn no_reply_expected_still_dispatches_without_emitting() {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        let bytes = message::Builder::method_call(
            Endian::Little,
            PORTAL_PATH,
            Some(PEER_INTERFACE),
            "Ping",
        )
        .destination(PORTAL_NAME)
        .sender(":1.9")
        .flags(message::FLAG_NO_REPLY_EXPECTED)
        .serial(7)
        .encode()
        .unwrap();
        let (request, _) = message::decode(&bytes, 0).unwrap();
        let mut handles = Handles::default();
        let mut serials = 9;
        let outbound = dispatch(&request, &settings, &mut handles, &mut serials).unwrap();
        assert!(outbound.frames.is_empty());
        assert!(outbound.retire.is_none());
    }
}
