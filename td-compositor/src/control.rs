//! The control channel: one connection, one request, one answer.
//!
//! A keyboard and a pointer are how a PERSON drives the compositor. This is
//! how a program does — `td-ctl` is a fourth name for this artifact, and what
//! it does is write one line to a socket the compositor binds beside its
//! Wayland ones.
//!
//! Not a Wayland extension, and deliberately. A caller here has no surface, no
//! buffer and no registry: it is a one-shot that asks a question or gives one
//! order and exits, so an extension would be a protocol binding for a client
//! that does not otherwise exist. The separate socket also keeps the surface
//! out of the JAIL — td-jail names the authorities it passes through one at a
//! time and this is not among them, so a confined application cannot drive the
//! session confining it, where an extension on the public Wayland socket would
//! be reachable by everything that can open a window.
//!
//! The stock service admits the human kernel peer through the shared session
//! policy before reading a request. Its socket is cross-UID connectable beneath
//! the compositor-owned runtime directory. Direct development sessions retain
//! mode-0600 sockets in their private runtime directories.

use crate::allocation::{self, Alloc};
use std::borrow::Cow;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::authority::{
    CacheAnswer, CacheRecord, CacheVerb, GrantAccess, GrantAnswer, GrantKind, GrantNetwork,
    GrantOutcome, GrantRequest, GrantVerb, GRANT_PATH_BYTES,
};
use crate::job_name::Name as JobName;
use crate::layout::{Command, Direction, Presentation, Rect, FINAL_WORKSPACE, INITIAL_WORKSPACE};
use crate::reportable::reportable;
use crate::runtime::{Runtime, Sent};
use crate::scene::SurfaceKey;
use crate::session::SocketPolicy;
use crate::socket;

/// A request is one line and every verb is short, so anything approaching this
/// is a caller that has lost the protocol rather than one with a lot to say.
const REQUEST_LIMIT: usize = 1024;
/// A `grant` or `revoke` line's bound, the one request that carries a path:
/// its verb, kind and application name and a directory of up to 1024 bytes.
const GRANT_REQUEST_LIMIT: usize = 2048;

/// The bound on the request line read so far: a grant's while it begins
/// with `grant ` or `revoke `, every other request's otherwise.
fn request_limit(read: &[u8]) -> usize {
    if read.starts_with(b"grant ") || read.starts_with(b"revoke ") {
        GRANT_REQUEST_LIMIT
    } else {
        REQUEST_LIMIT
    }
}

/// A bound on ONE conversation — not on one `read`, which is what a socket
/// timeout gives and what an earlier draft of this relied on. `SO_RCVTIMEO`
/// restarts with every syscall, so a caller trickling one byte under it holds
/// the thread for the request limit TIMES the timeout, and the loop below is
/// serial, so that is every other caller's wait too. The deadline is what
/// makes the bound the one §15 claims. The runtime lock is never held across
/// either wait, so a slow caller cannot stop the session either.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// A title is reported to say WHICH window, not to reproduce it, and a client
/// picks its own. Bounded so one cannot make a report no caller will read.
const TITLE_LIMIT: usize = 200;
const MAX_CAPTURE_BYTES: usize = crate::MAX_UI_FRAME_BYTES / 4 * 3 + 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClipboardAction {
    Status,
    Release,
    Drop,
}

impl ClipboardAction {
    fn verb(self) -> &'static str {
        match self {
            Self::Status => "clipboard-status",
            Self::Release => "clipboard-release",
            Self::Drop => "clipboard-drop",
        }
    }
}

/// Layout orders share the keyboard's `Command` vocabulary. Synthetic key
/// requests additionally require the headless input grant at dispatch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Request {
    /// Report the public window layout without changing it.
    Layout,
    /// Report whether the lock surface is up: `locked` or `unlocked`. What
    /// the session's removable-media watcher reads before it mounts.
    LockState,
    JobFailed(JobName),
    JobClear(JobName),
    /// Report resume detection's count: `resumes N frames M`, the
    /// suspends this generation has seen and the client frames submitted
    /// while the last one's lock was owed (td-compositor/DESIGN.md item 7).
    ResumeState,
    /// Report, per window, what its own surface shows of a client dmabuf
    /// and what its client holds on fences: the state the dmabuf boot
    /// check reads (`DESIGN.md`, "Private dmabuf snapshots").
    Dmabuf,
    GpuSelftest,
    GpuStats,
    Workspace(u8),
    Send(u8),
    Focus(Direction),
    Move(Direction),
    Fullscreen,
    Present(Presentation),
    Group,
    /// The same three orders, aimed at a window the caller NAMES rather than
    /// at whichever one happens to be focused.
    ///
    /// `layout` hands out an id per window and, until these existed, nothing
    /// consumed one: a caller could read the arrangement and then only act on
    /// the focused window, so "put the browser on 3" meant counting `focus
    /// right` presses and hoping nothing moved in between. Naming a window is
    /// not a capability the compositor lacked — the POINTER names one every
    /// time it clicks — it is one no keyboard could spell.
    FocusWindow(u64),
    SendWindow(u64, u8),
    MoveWindow(u64, Direction),
    /// Evdev code and explicit Wayland milliseconds, never physical origin.
    Key {
        session: u128,
        time: u32,
        code: u16,
        pressed: bool,
    },
    ReleaseKeys {
        session: u128,
        time: u32,
    },
    Pointer {
        session: u128,
        report: crate::input::AutomationPointer,
    },
    ReleaseInput {
        session: u128,
        time: u32,
    },
    Capture,
    Observe,
    ObserveClient {
        session: u128,
        window: u64,
    },
    ClipboardArm {
        session: u128,
        window: u64,
    },
    Clipboard {
        session: u128,
        hold: u64,
        action: ClipboardAction,
    },
    /// td-software's: an application cache request root runs for a name
    /// in the registry's grammar, which root admits against the
    /// deployment (td-software/DESIGN.md §3).
    Application {
        verb: CacheVerb,
        name: ApplicationName,
    },
    /// Raise the named application's window, or ask root to start it, as
    /// its card entry does.
    Launch(ApplicationName),
    /// `grants KIND NAME`: the application's or sandbox's directory
    /// grants, and a sandbox's network, as root's table holds them
    /// (td-authd/DESIGN.md, "Grant requests").
    Grants {
        kind: GrantKind,
        name: ApplicationName,
    },
    /// `grant KIND NAME ro|rw PATH`: grant it one of the human's
    /// directories.
    Grant {
        kind: GrantKind,
        name: ApplicationName,
        access: GrantAccess,
        path: GrantPath,
    },
    /// `revoke KIND NAME PATH`: take that grant back.
    Revoke {
        kind: GrantKind,
        name: ApplicationName,
        path: GrantPath,
    },
    /// `network sandbox NAME off|host`: give that sandbox no network or
    /// the host's. An application's network is its declaration's.
    Network {
        name: ApplicationName,
        network: GrantNetwork,
    },
}

/// Borrow the offending word until the caller renders one diagnostic.
/// Parsing never builds an owned string or copies the rest of a line.
#[derive(Debug)]
enum Invalid<'a> {
    Text(&'static str),
    Needs(&'a str, &'static str),
    Wrong(&'a str, &'static str),
    Unknown(&'a str),
    Extra(&'a str, &'a str),
    PointerMissing(&'static str),
    Pointer(&'static str, &'static str),
    PointerRange(&'static str, u32),
    Workspace(u8),
}

impl From<&'static str> for Invalid<'_> {
    fn from(text: &'static str) -> Self {
        Self::Text(text)
    }
}

impl std::fmt::Display for Invalid<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text(reason) => out.write_str(reason),
            Self::Needs(verb, operand) => write!(out, "'{verb}' needs {operand}"),
            Self::Wrong(word, reason) => write!(out, "'{word}' {reason}"),
            Self::Unknown(word) => write!(out, "no such request '{word}'; try 'help'"),
            Self::Extra(verb, extra) => write!(out, "'{verb}' takes no argument '{extra}'"),
            Self::PointerMissing(field) => write!(out, "pointer needs {field}"),
            Self::Pointer(field, why) => write!(out, "pointer {field} {why}"),
            Self::PointerRange(field, max) => write!(out, "pointer {field} outside 0..={max}"),
            Self::Workspace(number) => write!(
                out,
                "workspace {number} is outside {INITIAL_WORKSPACE}-{FINAL_WORKSPACE}"
            ),
        }
    }
}

/// A directory below the human's home as a grant request carries it:
/// one to 1024 bytes, held by value so a request stays `Copy`. Its rules
/// (no reserved tree, no `..`, no control or reordering character) are
/// root's, which answers a path that breaks one with its reason.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GrantPath {
    bytes: [u8; GRANT_PATH_BYTES],
    length: u16,
}

impl GrantPath {
    fn parse(text: &str) -> Result<Self, &'static str> {
        if text.is_empty() {
            return Err("a grant needs a directory below your home");
        }
        // A newline or another control character would be cut or kept by
        // whichever end reads it: refused here, before anything is sent.
        if text.chars().any(char::is_control) {
            return Err("the directory holds a control character");
        }
        let mut bytes = [0; GRANT_PATH_BYTES];
        bytes
            .get_mut(..text.len())
            .ok_or("the directory is longer than 1024 bytes")?
            .copy_from_slice(text.as_bytes());
        let length = u16::try_from(text.len()).map_err(|_| "the directory is too long")?;
        Ok(Self { bytes, length })
    }

    pub fn as_str(&self) -> &str {
        self.bytes
            .get(..usize::from(self.length))
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .unwrap_or_default()
    }
}

/// The account kind a grant request names: `application` or `sandbox`;
/// a workspace takes no grants, its views coming from its launches' plans
/// (WORKLOADS.md, "Grants").
fn grant_kind<'a>(word: Option<&'a str>, verb: &'a str) -> Result<GrantKind, Invalid<'a>> {
    match word {
        Some("application") => Ok(GrantKind::Application),
        Some("sandbox") => Ok(GrantKind::Sandbox),
        Some("workspace") => Err(
            "workspace accounts take no grants: their views come from their launches' plans".into(),
        ),
        Some(other) => Err(Invalid::Wrong(
            other,
            "is not an account kind; try application or sandbox",
        )),
        None => Err(Invalid::Needs(
            verb,
            "an account kind: application or sandbox",
        )),
    }
}

const GRANT_OPERANDS: &str = "an account kind, its name and a directory";

/// `network KIND NAME off|host`, whose kind can only be `sandbox`.
fn network_request<'a>(
    mut words: impl Iterator<Item = &'a str>,
    verb: &'a str,
) -> Result<Request, Invalid<'a>> {
    match grant_kind(words.next(), verb)? {
        GrantKind::Sandbox => {}
        GrantKind::Application => {
            return Err(
                "an application's network is its declaration's; only a sandbox's is set".into(),
            )
        }
    }
    let name = ApplicationName::parse_named(words.next(), verb, GrantKind::Sandbox)?;
    let network = words
        .next()
        .and_then(GrantNetwork::from_word)
        .ok_or("'network' needs off or host")?;
    Ok(Request::Network { name, network })
}

/// `grant` and `revoke`, whose directory is the rest of the line after
/// one space, spaces and all; `None` for any other line.
fn grant_change(line: &str) -> Option<Result<Request, Invalid<'_>>> {
    let (verb, rest) = line.split_once(' ')?;
    let parse = || -> Result<Request, Invalid<'_>> {
        let mut fields = rest.splitn(if verb == "grant" { 4 } else { 3 }, ' ');
        let kind = grant_kind(fields.next(), verb)?;
        let name = ApplicationName::parse_named(fields.next(), verb, kind)?;
        if verb == "grant" {
            let access = fields
                .next()
                .and_then(GrantAccess::from_word)
                .ok_or("'grant' needs ro or rw before the directory")?;
            let path = GrantPath::parse(fields.next().unwrap_or_default())?;
            return Ok(Request::Grant {
                kind,
                name,
                access,
                path,
            });
        }
        let path = GrantPath::parse(fields.next().unwrap_or_default())?;
        Ok(Request::Revoke { kind, name, path })
    };
    match verb {
        "grant" | "revoke" => Some(parse()),
        _ => None,
    }
}

/// An application name as a request carries it: the registry's grammar,
/// at most 64 bytes, held by value so a request stays `Copy`. A sandbox's
/// name in a grant request is held the same way, since the ledger's
/// grammar is the registry's.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ApplicationName {
    bytes: [u8; 64],
    length: u8,
}

impl ApplicationName {
    fn parse<'a>(word: Option<&'a str>, verb: &'a str) -> Result<Self, Invalid<'a>> {
        Self::parse_named(word, verb, GrantKind::Application)
    }

    fn parse_named<'a>(
        word: Option<&'a str>,
        verb: &'a str,
        kind: GrantKind,
    ) -> Result<Self, Invalid<'a>> {
        let (needed, wrong) = match kind {
            GrantKind::Application => ("an application name", "is not an application name"),
            GrantKind::Sandbox => ("a sandbox name", "is not a sandbox name"),
        };
        let word = word.ok_or(Invalid::Needs(verb, needed))?;
        if !crate::authority::consent::application_name(word) {
            return Err(Invalid::Wrong(word, wrong));
        }
        let mut bytes = [0; 64];
        bytes
            .get_mut(..word.len())
            .ok_or("application name is too long")?
            .copy_from_slice(word.as_bytes());
        let length = u8::try_from(word.len()).map_err(|_| "application name is too long")?;
        Ok(Self { bytes, length })
    }

    pub fn as_str(&self) -> &str {
        self.bytes
            .get(..usize::from(self.length))
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .unwrap_or_default()
    }
}

/// The vocabulary, as one list, so the parser and the help text cannot drift:
/// `td-ctl help` prints this and `parse` accepts exactly it.
pub const USAGE: &[(&str, &str)] = &[
    (
        "layout",
        "report the windows, their workspaces and their rectangles",
    ),
    ("job-failed <name>", "show a personal job failure on the unlocked bar"),
    ("job-clear <name>", "clear that job's failure notice"),
    (
        "lock-state",
        "report whether the session is locked: locked or unlocked",
    ),
    (
        "resume-state",
        "report the suspends seen and the client frames painted before the last one's lock",
    ),
    (
        "dmabuf",
        "in the dmabuf test boot only, report what each window shows of a client dmabuf",
    ),
    ("gpu-selftest", "queue the offscreen amdgpu test once per session and log the result"),
    ("gpu-stats", "report cumulative GPU presentation, fallback and copy counters"),
    ("workspace <1-9>", "show that workspace"),
    (
        "send <1-9>",
        "move the focused window to that workspace, staying where you are",
    ),
    (
        "send <@id> <1-9>",
        "move that window to that workspace, staying where you are",
    ),
    ("focus <left|right|up|down>", "focus the window that way"),
    (
        "focus <@id>",
        "focus that window, showing its workspace when it is not in view",
    ),
    (
        "move <left|right|up|down>",
        "move the focused window that way",
    ),
    (
        "move <@id> <left|right|up|down>",
        "move that window that way, showing its workspace first",
    ),
    ("fullscreen", "toggle fullscreen for the focused window"),
    (
        "present <split|stacked|tabbed>",
        "how its container shows its windows",
    ),
    (
        "group",
        "group the focused window's container, or ungroup it",
    ),
    (
        "key <session> <time-ms> <1-247> <down|up>",
        "route a key on the named headless session",
    ),
    (
        "release-keys <session> <time-ms>",
        "release all keys owned by that headless keyboard",
    ),
    (
        "pointer <session> <time-ms> <x> <y> <buttons> <vertical> <horizontal>",
        "route one complete absolute pointer report on an enabled headless seat",
    ),
    (
        "release-input <session> <time-ms>",
        "release that headless seat's keys and pointer buttons",
    ),
    (
        "capture",
        "write a completed public PPM frame on an enabled headless capture channel",
    ),
    (
        "observe",
        "report headless session and completed-output identity without painting",
    ),
    (
        "observe-client <session> <@id>",
        "report that live client's applied commit and output identities",
    ),
    (
        "clipboard-arm <session> <@id>",
        "hold that focused receiver's next selection transfer",
    ),
    (
        "clipboard-status <session> <hold>",
        "report the current bounded clipboard hold",
    ),
    (
        "clipboard-release <session> <hold>",
        "forward the held descriptor to its original source",
    ),
    (
        "clipboard-drop <session> <hold>",
        "discard an armed or held clipboard transfer",
    ),
    (
        "status <application>",
        "report that application's cache and the operation root runs on it",
    ),
    (
        "install <application>",
        "have root install that Flathub application, answering at once",
    ),
    (
        "update <application>",
        "have root check that application's Flathub cache now",
    ),
    (
        "remove <application>",
        "have root remove that application, keeping its data",
    ),
    (
        "delete-data <application>",
        "have root delete a removed application's data",
    ),
    (
        "launch <application>",
        "raise that application's window, or have root start it if installed",
    ),
    (
        "grants <application|sandbox> <name>",
        "list the directories of your home that application or sandbox is granted, and a sandbox's network",
    ),
    (
        "grant <application|sandbox> <name> <ro|rw> <directory>",
        "grant it that directory below your home, read-only or writable, from its next launch",
    ),
    (
        "revoke <application|sandbox> <name> <directory>",
        "take that grant back, from its next launch",
    ),
    (
        "network sandbox <name> <off|host>",
        "give that sandbox no network or the host's, from its next launch",
    ),
];

impl Request {
    pub fn input_session(&self) -> Option<u128> {
        match self {
            Self::Key { session, .. }
            | Self::ReleaseKeys { session, .. }
            | Self::Pointer { session, .. }
            | Self::ReleaseInput { session, .. } => Some(*session),
            _ => None,
        }
    }

    /// Parse one request line. Errors are the caller's to read, so they name
    /// what was wrong rather than restating the whole grammar.
    pub fn parse_in(admission: &Alloc, line: &str) -> Result<Request, String> {
        Self::parse_line(line).map_err(|error| {
            let mut reason = String::new();
            // The two-token refusal fits one reservation even on the CLI.
            if let Invalid::Extra(verb, extra) = error {
                let length = verb
                    .len()
                    .saturating_add(extra.len())
                    .saturating_add("'' takes no argument ''".len());
                if allocation::reserve_string_in(admission, &mut reason, length).is_err() {
                    return String::new();
                }
            }
            if allocation::write_fmt_in(admission, &mut reason, format_args!("{error}")).is_err() {
                return String::new();
            }
            reason
        })
    }

    fn parse_line(line: &str) -> Result<Request, Invalid<'_>> {
        if let Some(change) = grant_change(line) {
            return change;
        }
        let mut words = line.split_whitespace();
        let verb = words.next().ok_or("empty request; try 'help'")?;
        let request = match verb {
            "layout" => Request::Layout,
            "lock-state" => Request::LockState,
            "job-failed" => Request::JobFailed(job_name(words.next())?),
            "job-clear" => Request::JobClear(job_name(words.next())?),
            "resume-state" => Request::ResumeState,
            "dmabuf" => Request::Dmabuf,
            "gpu-selftest" => Request::GpuSelftest,
            "gpu-stats" => Request::GpuStats,
            "workspace" => Request::Workspace(workspace(words.next(), verb)?),
            "send" => send_request(&mut words, verb)?,
            "focus" => focus_request(&mut words, verb)?,
            "move" => move_request(&mut words, verb)?,
            "fullscreen" => Request::Fullscreen,
            "present" => Request::Present(presentation(words.next())?),
            "group" => Request::Group,
            "key" => key_request(&mut words)?,
            "release-keys" => Request::ReleaseKeys {
                session: input_session(words.next())?,
                time: key_time(words.next())?,
            },
            "pointer" => pointer_request(&mut words)?,
            "release-input" => Request::ReleaseInput {
                session: input_session(words.next())?,
                time: key_time(words.next())?,
            },
            "capture" => Request::Capture,
            "observe" => Request::Observe,
            "observe-client" => Request::ObserveClient {
                session: input_session(words.next())?,
                window: window(words.next(), verb)?,
            },
            "clipboard-arm" => Request::ClipboardArm {
                session: input_session(words.next())?,
                window: window(words.next(), verb)?,
            },
            "clipboard-status" | "clipboard-release" | "clipboard-drop" => Request::Clipboard {
                session: input_session(words.next())?,
                hold: words
                    .next()
                    .and_then(parse_counter)
                    .filter(|n| *n > 0)
                    .ok_or("clipboard hold must be a positive canonical u64")?,
                action: if verb == "clipboard-status" {
                    ClipboardAction::Status
                } else if verb == "clipboard-release" {
                    ClipboardAction::Release
                } else {
                    ClipboardAction::Drop
                },
            },
            "status" | "install" | "update" | "remove" | "delete-data" => Request::Application {
                verb: CacheVerb::from_word(verb).ok_or("no such application request")?,
                name: ApplicationName::parse(words.next(), verb)?,
            },
            "launch" => Request::Launch(ApplicationName::parse(words.next(), verb)?),
            "grants" => {
                let kind = grant_kind(words.next(), verb)?;
                Request::Grants {
                    kind,
                    name: ApplicationName::parse_named(words.next(), verb, kind)?,
                }
            }
            "network" => network_request(&mut words, verb)?,
            // With operands these are `grant_change`'s.
            "grant" | "revoke" => return Err(Invalid::Needs(verb, GRANT_OPERANDS)),
            other => return Err(Invalid::Unknown(other)),
        };
        // Refused rather than ignored: a caller spelling an argument this verb
        // does not take has asked for something, and answering `ok` to a
        // request nobody made is the worst of the three answers available.
        if let Some(extra) = words.next() {
            return Err(Invalid::Extra(verb, extra));
        }
        Ok(request)
    }

    /// A grant request's form for the authority worker.
    fn grant_parts(&self) -> Option<(GrantVerb, GrantKind, &str, &str)> {
        let (verb, kind, name, path) = match self {
            Request::Grants { kind, name } => (GrantVerb::List, *kind, name, ""),
            Request::Grant {
                kind,
                name,
                access,
                path,
            } => (GrantVerb::Grant(*access), *kind, name, path.as_str()),
            Request::Revoke { kind, name, path } => (GrantVerb::Revoke, *kind, name, path.as_str()),
            Request::Network { name, network } => {
                (GrantVerb::Network(*network), GrantKind::Sandbox, name, "")
            }
            _ => return None,
        };
        Some((verb, kind, name.as_str(), path))
    }

    fn grant_request_in(
        &self,
        admission: &crate::allocation::Alloc,
    ) -> Result<Option<GrantRequest>, crate::allocation::Error> {
        let Some((verb, kind, name, path)) = self.grant_parts() else {
            return Ok(None);
        };
        Ok(Some(GrantRequest {
            verb,
            kind,
            name: crate::allocation::string_in(admission, name)?,
            path: crate::allocation::string_in(admission, path)?,
        }))
    }
}

impl std::fmt::Display for Request {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Request::Layout => out.write_str("layout"),
            Request::LockState => out.write_str("lock-state"),
            Request::JobFailed(name) => write!(out, "job-failed {name}"),
            Request::JobClear(name) => write!(out, "job-clear {name}"),
            Request::ResumeState => out.write_str("resume-state"),
            Request::Dmabuf => out.write_str("dmabuf"),
            Request::GpuSelftest => out.write_str("gpu-selftest"),
            Request::GpuStats => out.write_str("gpu-stats"),
            Request::Workspace(number) => write!(out, "workspace {number}"),
            Request::Send(number) => write!(out, "send {number}"),
            Request::Focus(direction) => write!(out, "focus {}", direction_word(direction)),
            Request::Move(direction) => write!(out, "move {}", direction_word(direction)),
            Request::Fullscreen => out.write_str("fullscreen"),
            Request::Present(presentation) => {
                write!(out, "present {}", presentation_word(presentation))
            }
            Request::Group => out.write_str("group"),
            Request::Key {
                session,
                time,
                code,
                pressed,
            } => {
                write!(
                    out,
                    "key {session:032x} {time} {code} {}",
                    if pressed { "down" } else { "up" }
                )
            }
            Request::ReleaseKeys { session, time } => {
                write!(out, "release-keys {session:032x} {time}")
            }
            Request::Pointer { session, report } => write!(
                out,
                "pointer {session:032x} {} {} {} {} {} {}",
                report.time, report.x, report.y, report.buttons, report.vertical, report.horizontal,
            ),
            Request::ReleaseInput { session, time } => {
                write!(out, "release-input {session:032x} {time}")
            }
            Request::Capture => out.write_str("capture"),
            Request::Observe => out.write_str("observe"),
            Request::ObserveClient { session, window } => {
                write!(out, "observe-client {session:032x} @{window}")
            }
            Request::ClipboardArm { session, window } => {
                write!(out, "clipboard-arm {session:032x} @{window}")
            }
            Request::Clipboard {
                session,
                hold,
                action,
            } => {
                write!(out, "{} {session:032x} {hold}", action.verb())
            }
            Request::FocusWindow(handle) => write!(out, "focus @{handle}"),
            Request::SendWindow(handle, number) => {
                write!(out, "send @{handle} {number}")
            }
            Request::MoveWindow(handle, direction) => {
                write!(out, "move @{handle} {}", direction_word(direction))
            }
            Request::Application { verb, name } => write!(out, "{} {}", verb.word(), name.as_str()),
            Request::Launch(name) => write!(out, "launch {}", name.as_str()),
            Request::Grants { kind, name } => {
                write!(out, "grants {} {}", kind.word(), name.as_str())
            }
            Request::Grant {
                kind,
                name,
                access,
                path,
            } => write!(
                out,
                "grant {} {} {} {}",
                kind.word(),
                name.as_str(),
                access.word(),
                path.as_str()
            ),
            Request::Revoke { kind, name, path } => {
                write!(
                    out,
                    "revoke {} {} {}",
                    kind.word(),
                    name.as_str(),
                    path.as_str()
                )
            }
            Request::Network { name, network } => {
                write!(out, "network sandbox {} {}", name.as_str(), network.word())
            }
        }
    }
}

/// How a handle is written, in the report and in a request alike, so a caller
/// feeds one straight back without transforming it.
///
/// The `@` is what keeps the grammar unambiguous: `send <1-9>` sends the
/// FOCUSED window, so a bare number as a handle would make `send 7` mean
/// "send the focused window to workspace 7" to the parser and "send window 7
/// somewhere" to the person, with no way to tell which was meant.
struct Handle(Option<u64>);

impl std::fmt::Display for Handle {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(handle) = self.0 {
            write!(out, "@{handle}")?;
        }
        Ok(())
    }
}

fn key_time(word: Option<&str>) -> Result<u32, &'static str> {
    let word = word.ok_or("input request needs time-ms")?;
    if word.is_empty() || !word.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("time-ms must be an unsigned decimal u32");
    }
    word.parse().map_err(|_| "time-ms outside u32")
}

fn job_name(word: Option<&str>) -> Result<JobName, &'static str> {
    JobName::parse(word.ok_or("a job name is required")?)
}

fn parse_session(word: &str) -> Option<u128> {
    if word.len() != 32
        || !word
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    u128::from_str_radix(word, 16).ok()
}

fn input_session(word: Option<&str>) -> Result<u128, &'static str> {
    word.and_then(parse_session)
        .ok_or("request needs the 32-lowercase-hex session identity")
}

fn key_request<'a>(words: &mut impl Iterator<Item = &'a str>) -> Result<Request, &'static str> {
    let session = input_session(words.next())?;
    let time = key_time(words.next())?;
    let word = words.next().ok_or("key needs an evdev code")?;
    if word.is_empty() || !word.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("key code must be an unsigned decimal in 1..=247");
    }
    let code: u16 = word.parse().map_err(|_| "key code outside 1..=247")?;
    if !(1..=247).contains(&code) {
        return Err("key code outside 1..=247");
    }
    let pressed = match words.next() {
        Some("down") => true,
        Some("up") => false,
        _ => return Err("key state must be 'down' or 'up'"),
    };
    Ok(Request::Key {
        session,
        time,
        code,
        pressed,
    })
}

fn pointer_unsigned(
    word: Option<&str>,
    field: &'static str,
    max: u32,
) -> Result<u32, Invalid<'static>> {
    let word = word.ok_or(Invalid::PointerMissing(field))?;
    if word.is_empty() || !word.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Invalid::Pointer(field, "must be unsigned decimal"));
    }
    let value = word
        .parse::<u32>()
        .map_err(|_| Invalid::Pointer(field, "outside u32"))?;
    if value > max {
        return Err(Invalid::PointerRange(field, max));
    }
    Ok(value)
}

fn pointer_wheel(word: Option<&str>, field: &'static str) -> Result<i32, Invalid<'static>> {
    let word = word.ok_or(Invalid::PointerMissing(field))?;
    let digits = word.strip_prefix('-').unwrap_or(word);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Invalid::Pointer(
            field,
            "must be signed decimal without '+'",
        ));
    }
    let value = word
        .parse::<i32>()
        .map_err(|_| Invalid::Pointer(field, "outside i32"))?;
    if !(-120..=120).contains(&value) {
        return Err(Invalid::Pointer(field, "outside -120..=120 detents"));
    }
    Ok(value)
}

fn pointer_request<'a>(
    words: &mut impl Iterator<Item = &'a str>,
) -> Result<Request, Invalid<'static>> {
    let session = input_session(words.next())?;
    let time = key_time(words.next())?;
    let x = pointer_unsigned(words.next(), "x", 16383)?;
    let y = pointer_unsigned(words.next(), "y", 16383)?;
    let buttons = u8::try_from(pointer_unsigned(words.next(), "buttons", 255)?)
        .map_err(|_| "pointer buttons outside u8")?;
    let vertical = pointer_wheel(words.next(), "vertical")?;
    let horizontal = pointer_wheel(words.next(), "horizontal")?;
    Ok(Request::Pointer {
        session,
        report: crate::input::AutomationPointer {
            time,
            x,
            y,
            buttons,
            vertical,
            horizontal,
        },
    })
}

/// Whether a word NAMES a window rather than describing one.
///
/// An id BEGINS with `@` and nothing else in this grammar does — not a
/// direction, not a workspace number — so the overloaded verbs tell their two
/// forms apart by shape rather than by counting arguments. A word beginning
/// `@` that is not a well-formed id is an error and not a fall-through to the
/// other form, or `send @x 3` would complain about a workspace number.
///
/// `starts_with` and not `contains`: a malformed argument that happens to hold
/// an `@` somewhere is not an attempt to name a window, and swallowing it here
/// would answer `move 1@2 left` with a complaint about the id rather than
/// about the thing that is actually wrong with it.
///
/// The sigil is what makes the shape legible at all. `send <1-9>` already
/// means "send the FOCUSED window there", so a bare number would make
/// `send 7` ambiguous between that and "send window 7", and counting
/// arguments to resolve it would silently pick one reading of a request the
/// caller could not have known was ambiguous.
fn names_window(word: Option<&str>) -> bool {
    word.is_some_and(|word| word.starts_with('@'))
}

fn window<'a>(word: Option<&'a str>, verb: &'a str) -> Result<u64, Invalid<'a>> {
    let word = word.ok_or(Invalid::Needs(verb, "a window id"))?;
    let bad = || Invalid::Wrong(word, "is not a window id; ids look like @12");
    let digits = word.strip_prefix('@').ok_or_else(bad)?;
    // ONE spelling, which `u64::from_str` alone does not give: it accepts a
    // leading `+` and any number of leading zeros, so `@+5`, `@05` and `@5`
    // would be three ways to say one window, each arrived at silently. That is
    // the failure `@@5` is refused for, and worse — a caller pasting `@` onto
    // a padded or signed number never learns it was forgiven, and two callers
    // comparing notes disagree about what they addressed. So: digits, at least
    // one, and no leading zero. `@0` goes with them rather than resolving to
    // nothing, because 0 is not a name this compositor ever mints and telling
    // a caller its id is malformed beats telling it the window is gone.
    let leading_zero = digits.starts_with('0');
    if digits.is_empty() || leading_zero || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(bad());
    }
    digits.parse().map_err(|_| bad())
}

/// The overloaded verbs. Each is its own function so the parser's `match`
/// keeps ONE ARM PER LINE: the test that walks it reads arms off lines, and a
/// block arm would put this logic where that walk cannot see it. The verb
/// still appears on its arm, so nothing hides — only the argument's shape is
/// decided here.
fn focus_request<'a>(
    words: &mut impl Iterator<Item = &'a str>,
    verb: &'a str,
) -> Result<Request, Invalid<'a>> {
    let word = words.next();
    if names_window(word) {
        return Ok(Request::FocusWindow(window(word, verb)?));
    }
    retired_here(word)?;
    Ok(Request::Focus(direction(word, verb)?))
}

fn send_request<'a>(
    words: &mut impl Iterator<Item = &'a str>,
    verb: &'a str,
) -> Result<Request, Invalid<'a>> {
    let word = words.next();
    if names_window(word) {
        let handle = window(word, verb)?;
        return Ok(Request::SendWindow(handle, workspace(words.next(), verb)?));
    }
    retired_here(word)?;
    Ok(Request::Send(workspace(word, verb)?))
}

fn move_request<'a>(
    words: &mut impl Iterator<Item = &'a str>,
    verb: &'a str,
) -> Result<Request, Invalid<'a>> {
    let word = words.next();
    if names_window(word) {
        let handle = window(word, verb)?;
        return Ok(Request::MoveWindow(handle, direction(words.next(), verb)?));
    }
    retired_here(word)?;
    Ok(Request::Move(direction(word, verb)?))
}

/// Refuse the address this channel used to take, where it could have been
/// written: the FIRST argument of a verb that took one.
///
/// `send 1:5 3` is a caller working from an old report or an old note, and
/// "1:5 is not a workspace number" sends it to correct the one word in the
/// line that was right. Asked only here and not inside the shared argument
/// parsers, because `send @1 1:5` and `workspace 1:5` never held an address
/// in that position — telling THEM about a retired form would be the same
/// misdirection the other way round.
fn retired_here(word: Option<&str>) -> Result<(), Invalid<'_>> {
    match word.and_then(retired_address) {
        Some(retired) => Err(retired),
        None => Ok(()),
    }
}

/// Whether a word is shaped like the retired `client:object` address. Both
/// halves must be there and both must be digits: an empty half makes the
/// digit check vacuously true, and a word that never looked like an address
/// keeps its own complaint.
fn retired_address(word: &str) -> Option<Invalid<'_>> {
    let (client, object) = word.split_once(':')?;
    if client.is_empty() || object.is_empty() {
        return None;
    }
    if !client
        .bytes()
        .chain(object.bytes())
        .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(Invalid::Wrong(
        word,
        "is the retired client:object address; windows are named \
         @12 now, and `layout` prints the one to use",
    ))
}

fn workspace<'a>(word: Option<&'a str>, verb: &'a str) -> Result<u8, Invalid<'a>> {
    let word = word.ok_or(Invalid::Needs(verb, "a workspace number"))?;
    let number: u8 = word
        .parse()
        .map_err(|_| Invalid::Wrong(word, "is not a workspace number"))?;
    if !(INITIAL_WORKSPACE..=FINAL_WORKSPACE).contains(&number) {
        return Err(Invalid::Workspace(number));
    }
    Ok(number)
}

fn direction<'a>(word: Option<&'a str>, verb: &'a str) -> Result<Direction, Invalid<'a>> {
    let word = word.ok_or(Invalid::Needs(verb, "a direction"))?;
    match word {
        "left" => Ok(Direction::Left),
        "right" => Ok(Direction::Right),
        "up" => Ok(Direction::Up),
        "down" => Ok(Direction::Down),
        other => Err(Invalid::Wrong(
            other,
            "is not a direction; try left, right, up or down",
        )),
    }
}

fn presentation(word: Option<&str>) -> Result<Presentation, Invalid<'_>> {
    let word = word.ok_or("'present' needs a presentation")?;
    match word {
        "split" => Ok(Presentation::Split),
        "stacked" => Ok(Presentation::Stacked),
        "tabbed" => Ok(Presentation::Tabbed),
        other => Err(Invalid::Wrong(
            other,
            "is not a presentation; try split, stacked or tabbed",
        )),
    }
}

fn direction_word(direction: Direction) -> &'static str {
    match direction {
        Direction::Left => "left",
        Direction::Right => "right",
        Direction::Up => "up",
        Direction::Down => "down",
    }
}

fn presentation_word(presentation: Presentation) -> &'static str {
    match presentation {
        Presentation::Split => "split",
        Presentation::Stacked => "stacked",
        Presentation::Tabbed => "tabbed",
    }
}

/// One window, as the report names it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ControlWindow<T> {
    /// What a caller ADDRESSES this window by, and what `id=` prints. Minted
    /// once per window and never reissued, so an id from a stale report names
    /// nothing rather than whatever reused its object number.
    pub handle: u64,
    /// The Wayland pair, reported as `object=` for diagnosis only. It is what
    /// the compositor keys its own scene by and what appears in its logs, so
    /// withholding it would make a report harder to line up against them —
    /// but it is not addressable, because it is exactly what a client may
    /// reuse.
    pub key: SurfaceKey,
    pub workspace: u8,
    /// Where it is laid out. Present for a window on a workspace nobody is
    /// looking at too, where it is where the window WOULD be: the arrangement
    /// of a hidden workspace is computed for the same output as the shown one,
    /// so the answer exists and refusing to give it would be a second rule.
    pub rect: Rect,
    pub visible: bool,
    pub focused: bool,
    pub fullscreen: bool,
    /// Drawn, reported, and NOT a leaf of any workspace tree: a portal dialog,
    /// which `Layout::float` takes out of the tiling while leaving it on
    /// screen. The addressed orders refuse one, so the report says which
    /// windows they are rather than leaving a caller to find out by being
    /// told a window it can see does not exist.
    pub floating: bool,
    /// The HANDLE of the window this one is constrained to, if any: an
    /// xdg-shell parent, an imported foreign one, or a portal's. A handle
    /// rather than a key because a caller acts on what it reads here, and the
    /// pair is not addressable. Reported because it changes what
    /// an addressed order DOES — the compositor keeps a family on one
    /// workspace and its topmost constrained child above its ancestor, so
    /// naming any member reaches the family rather than the member alone.
    /// Without the field a caller could see neither the relationship nor a
    /// reason for the answer it got.
    pub parent: Option<u64>,
    /// The client's own `xdg_toplevel.set_app_id`, or `None` from a client
    /// that set none. This is the field a caller can PREDICT: a handle is
    /// stable for as long as its window and longer, but it is still a number
    /// this compositor made up — it means nothing to a person and differs
    /// between two runs of the same session — so an agent told to put "the
    /// browser" somewhere has nothing else to match on.
    pub app_id: Option<T>,
    /// The client's own `xdg_toplevel.set_title`, or `None` from a client that
    /// has set none. NOT the app id, which is its own field beside this one:
    /// a client sets the two separately, and they answer different questions
    /// — a caller matching on what a window IS wants the app id, while one
    /// showing a person which window it is wants the title.
    pub title: Option<T>,
}

/// Everything the report says, sampled under ONE lock. One method rather than
/// an accessor per field so a report cannot describe two different instants —
/// a window list from before a switch beside the workspace number from after
/// it would be a screen that never existed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ControlSnapshot<T> {
    pub width: usize,
    pub height: usize,
    pub cursor: crate::frame_clock::CursorStats,
    pub active_workspace: u8,
    pub occupied: Vec<u8>,
    pub windows: Vec<ControlWindow<T>>,
    /// The open-with card, if it is up.
    pub open_with: Option<OpenWithReport>,
}

/// What the report says of the open-with card: the handlers it offers, or
/// that it asks about a session, and whether it would take a key now. Never
/// the file, the link or the caller, which a reader waiting to press does not
/// need and the session's other programs need not learn here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OpenWithReport {
    /// None for a session's card.
    pub rows: Option<crate::open_with::Handlers>,
    pub settled: bool,
}

/// A card's rows as the report spells them: comma-joined, in row order, or
/// `session` for the one a session's card has. No handler is named so.
struct Rows(Option<crate::open_with::Handlers>);

impl std::fmt::Display for Rows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Some(handlers) = self.0 else {
            return f.write_str(crate::open_with::SESSION);
        };
        for (at, name) in handlers.iter().enumerate() {
            if at > 0 {
                f.write_str(",")?;
            }
            f.write_str(name)?;
        }
        Ok(())
    }
}

/// Render the report: one record per line, `key=value` fields in a fixed
/// order, in the house style of every other machine-readable line td writes.
///
/// `title` is LAST on its line and runs to the end of it, because a title has
/// spaces in it and a field that can eat the next one would have to be quoted;
/// last means the reader can take the rest of the line and stop. It is one of
/// TWO fields a client chooses — `app_id` is the other — so it is one of the
/// two that could forge a record: a title carrying a newline would otherwise
/// print a `window` line of the client's own writing, and `Title` is
/// what stops that. `AppId` is the same job at a different position —
/// a field that is not last has to be one word as well as one line.
///
/// A reader should take `title` as everything after `" title="`, with the
/// leading space, and split the rest on whitespace. An app id may contain
/// `=`, so a reader that hunts for the first `title=` anywhere in the line
/// can be steered to a client's own text — the one grammar trap a second
/// client-chosen field before the last one introduces.
impl<T: AsRef<str>> std::fmt::Display for ControlSnapshot<T> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `windows` counts the records BELOW, so a reader can tell a report that
        // stopped early from a shorter one. The answer's body can be abandoned
        // part way — a deadline, or the socket's write timeout — and §15 named
        // that limit without closing it: the terminator check refuses a body that
        // stops mid-record, and this refuses one that stops between records.
        write!(
            out,
            "output width={} height={} {} windows={}\nworkspace active={} occupied=",
            self.width,
            self.height,
            self.cursor,
            self.windows.len(),
            self.active_workspace
        )?;
        for (at, number) in self.occupied.iter().enumerate() {
            if at != 0 {
                out.write_str(",")?;
            }
            write!(out, "{number}")?;
        }
        // The open-with card follows on every report, up or not, so a reader
        // waiting for it to close reads `shown=no` rather than a line gone
        // missing. Its rows are the compositor's own handler names, never a
        // client's text.
        let (shown, settled) = match self.open_with {
            Some(card) => ("yes", if card.settled { "yes" } else { "no" }),
            None => ("no", "no"),
        };
        let rows = self
            .open_with
            .map_or_else(|| Some(Default::default()), |card| card.rows);
        writeln!(
            out,
            "\nopen-with shown={shown} rows={} settled={settled}",
            Rows(rows)
        )?;
        for window in &self.windows {
            writeln!(
                out,
                "window id={} object={}:{} workspace={} x={} y={} width={} \
                 height={} visible={} focused={} fullscreen={} floating={} \
                 parent={} app_id={} title={}",
                Handle(Some(window.handle)),
                window.key.client,
                window.key.object,
                window.workspace,
                window.rect.x,
                window.rect.y,
                window.rect.width,
                window.rect.height,
                window.visible,
                window.focused,
                window.fullscreen,
                window.floating,
                Handle(window.parent),
                AppId(window.app_id.as_ref().map(AsRef::as_ref)),
                Title(window.title.as_ref().map(AsRef::as_ref)),
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub fn report(snapshot: &ControlSnapshot<String>) -> String {
    snapshot.to_string()
}

/// One window's record in the `dmabuf` report: what its own surface shows
/// and what its client holds, sampled under the runtime lock.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DmabufWindow<'a> {
    pub handle: u64,
    /// The client's commits held on a fence now: at most two.
    pub held: usize,
    /// The client's run of fences that passed their bound, which three end.
    pub expiries: u8,
    /// Whether the window's own surface shows a client dmabuf.
    pub dmabuf: bool,
    /// That dmabuf's landed copy, sampled at its middle pixel as red,
    /// green and blue; `None` with no copy landed or no dmabuf shown.
    pub pixel: Option<[u8; 3]>,
    pub app_id: Option<&'a str>,
}

/// A sampled pixel as the `dmabuf` report spells it: `rrggbb`, or `none`.
struct Pixel(Option<[u8; 3]>);

impl std::fmt::Display for Pixel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some([red, green, blue]) => write!(f, "{red:02x}{green:02x}{blue:02x}"),
            None => f.write_str("none"),
        }
    }
}

/// Render the `dmabuf` report: a count line, then one record per window in
/// `layout`'s order, `app_id` last for the reason the layout gives `title`.
fn dmabuf_report_in<'a>(
    admission: &Alloc,
    windows: impl ExactSizeIterator<Item = DmabufWindow<'a>>,
) -> Result<String, allocation::FormatError> {
    let mut out = allocation::format_in(
        admission,
        format_args!("dmabuf windows={}\n", windows.len()),
    )?;
    for window in windows {
        allocation::write_fmt_in(
            admission,
            &mut out,
            format_args!(
                "dmabuf-window id=@{} held={} expiries={} shows={} pixel={} app_id={}\n",
                window.handle,
                window.held,
                window.expiries,
                if window.dmabuf { "dmabuf" } else { "other" },
                Pixel(window.pixel),
                AppId(window.app_id),
            ),
        )?;
    }
    Ok(out)
}

/// A title fit to put on a line of a record: nothing a client sets can end the
/// line early and write a record of its own, or misrepresent how the line
/// reads, and it is bounded so nothing can make a report too long to read.
///
/// Replaced rather than dropped: a title of nothing but tabs should still
/// report as a title that is there, and collapsing it to the empty string
/// would report it as a client that set none.
struct Title<'a>(Option<&'a str>);

impl std::fmt::Display for Title<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use std::fmt::Write;
        for character in self.0.unwrap_or_default().chars().take(TITLE_LIMIT) {
            out.write_char(if reportable(character) {
                character
            } else {
                ' '
            })?;
        }
        Ok(())
    }
}

/// The app id, as ONE WORD.
///
/// `Title` may keep its spaces because a title is last on its line and
/// runs to the end of it. Every field before it has to be a single token or
/// the fields after stop being where a reader expects them, so whitespace is
/// replaced here as well as everything `reportable` refuses. An app id in the
/// wild is reverse-DNS and contains none; this is for the client that sends
/// one anyway, and for the same reason `Title` exists.
///
/// Empty is absent, which is `Scene::set_app_id`'s own rule — a client cannot
/// store an empty one — so `app_id=` says "this client set none" without a
/// second marker to explain.
struct AppId<'a>(Option<&'a str>);

impl std::fmt::Display for AppId<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use std::fmt::Write;
        for character in self.0.unwrap_or_default().chars().take(TITLE_LIMIT) {
            out.write_char(if character.is_whitespace() || !reportable(character) {
                '_'
            } else {
                character
            })?;
        }
        Ok(())
    }
}

/// Apply one request and answer it. The report is BUILT here, under the
/// caller's lock, and written after it is released.
pub fn apply(runtime: &mut Runtime, request: Request) -> Result<Answer, String> {
    let command = match request {
        Request::ClipboardArm { session, window } => {
            return runtime
                .arm_clipboard_hold(session, window)
                .map(Answer::Report);
        }
        Request::Clipboard {
            session,
            hold,
            action,
        } => {
            return runtime
                .clipboard_hold(session, hold, action)
                .map(Answer::Report);
        }
        // A window's content is not the control channel's to tell: only the
        // dmabuf test boot, whose oracle reads it, is answered.
        Request::Dmabuf if !runtime.dmabuf_test_mode() => {
            return Ok(Answer::NoSuchRequest(DMABUF_UNKNOWN));
        }
        Request::Layout | Request::Dmabuf => {
            let admission = &runtime.admission;
            let snapshot = runtime
                .control_snapshot_in(admission, std::convert::identity)
                .map_err(|_| String::new())?;
            let report = if request == Request::Layout {
                allocation::format_in(admission, format_args!("{snapshot}"))
            } else {
                dmabuf_report_in(admission, runtime.dmabuf_windows(snapshot))
            };
            return report.map(Answer::Report).map_err(|_| String::new());
        }
        Request::GpuStats => {
            let stats = runtime.gpu_stats().ok_or_else(|| {
                crate::allocation::string_in(&runtime.admission, "GPU statistics unavailable")
                    .unwrap_or_default()
            })?;
            let report = crate::allocation::format_in(&runtime.admission, format_args!("{stats}"))
                .map_err(|_| String::new())?;
            return Ok(Answer::Report(report));
        }
        Request::GpuSelftest => {
            let Some(card) = take_diagnostic_card(runtime) else {
                return Ok(Answer::GpuUnavailable);
            };
            let worker = std::thread::Builder::new().spawn(move || {
                if let Err(error) = gpu_selftest(&card) {
                    eprintln!("TD-GPU-SELFTEST FAIL supervisor {error}");
                }
            });
            if let Err(error) = worker {
                eprintln!("TD-GPU-SELFTEST FAIL start supervisor {error}");
                return Ok(Answer::GpuStartFailed);
            }
            return Ok(Answer::Ok);
        }
        Request::JobFailed(name) | Request::JobClear(name) => {
            return Ok(
                if runtime.job_notice(name, matches!(request, Request::JobFailed(_)))? {
                    Answer::Ok
                } else {
                    Answer::NoticeBusy
                },
            );
        }
        Request::LockState => {
            let state = if runtime.session_locked() {
                "locked\n"
            } else {
                "unlocked\n"
            };
            return allocation::string_in(&runtime.admission, state)
                .map(Answer::Report)
                .map_err(|_| String::new());
        }
        Request::ResumeState => {
            let (resumes, frames) = runtime.resume_state();
            let report = crate::allocation::format_in(
                &runtime.admission,
                format_args!("resumes {resumes} frames {frames}\n"),
            )
            .map_err(|_| String::new())?;
            return Ok(Answer::Report(report));
        }
        Request::Capture | Request::Observe | Request::ObserveClient { .. } => {
            return Ok(Answer::CaptureDisabled);
        }
        Request::Key { .. }
        | Request::ReleaseKeys { .. }
        | Request::Pointer { .. }
        | Request::ReleaseInput { .. } => return Ok(Answer::InputDisabled),
        // Answered beside the authority, which this path does not have.
        Request::Application { .. }
        | Request::Launch(_)
        | Request::Grants { .. }
        | Request::Grant { .. }
        | Request::Revoke { .. }
        | Request::Network { .. } => return Ok(Answer::ApplicationsDisabled),
        Request::Workspace(number) => Command::SwitchWorkspace(number),
        Request::Send(number) => Command::MoveToWorkspace(number),
        Request::Focus(direction) => Command::Focus(direction),
        Request::Move(direction) => Command::Move(direction),
        Request::Fullscreen => Command::ToggleFullscreen,
        Request::Present(presentation) => Command::SetPresentation(presentation),
        Request::Group => Command::ToggleGrouped,
        // Aimed at a NAMED window, so each answers whether the window was
        // there. That is the caller's mistake and not the compositor's, which
        // is why it comes back as its own answer rather than as an `Err`: an
        // `Err` here means the session could not, and telling a caller to go
        // and look at the session because they typed a stale id is the wrong
        // instruction.
        Request::FocusWindow(handle) => {
            let Some(key) = runtime.window_for_handle(handle) else {
                return Ok(Answer::NoSuchWindow(handle));
            };
            let acted = runtime.control_focus(key)?;
            return found(runtime, handle, key, acted);
        }
        Request::SendWindow(handle, number) => {
            let Some(key) = runtime.window_for_handle(handle) else {
                return Ok(Answer::NoSuchWindow(handle));
            };
            return match runtime.control_send(key, number)? {
                Sent::Done => Ok(Answer::Ok),
                Sent::NoWindow => found(runtime, handle, key, false),
                // Floating is asked HERE rather than in the runtime because it
                // is a property of the answer and not of the move: the refusal
                // is the same either way, and only the sentence differs. The
                // NAME came with the root, since only the runtime can say
                // which ancestor is still nameable.
                Sent::FollowsParent { root, named } if runtime.is_floating(root) => {
                    Ok(Answer::FamilyStuck(handle, named))
                }
                Sent::FollowsParent { named, .. } => Ok(Answer::FollowsParent(handle, named)),
            };
        }
        Request::MoveWindow(handle, direction) => {
            let Some(key) = runtime.window_for_handle(handle) else {
                return Ok(Answer::NoSuchWindow(handle));
            };
            let acted = runtime.control_move(key, direction)?;
            return found(runtime, handle, key, acted);
        }
    };
    // `Runtime::command`, the keyboard's own path, whole-output damage and
    // all: a scripted tiling command is the same gesture as the typed one and
    // must not repair the screen a different amount.
    runtime.command(command)?;
    Ok(Answer::Ok)
}

/// What one request produced. Three cases because there are three answers on
/// the wire, and folding "no such window" into `Err` would have reported the
/// caller's mistake with the status that means the compositor's.
#[derive(Debug)]
pub enum Answer {
    Ok,
    NoticeBusy,
    GpuUnavailable,
    GpuStartFailed,
    InputDisabled,
    /// An application request reached a compositor without the paired
    /// authority, which alone can ask root.
    ApplicationsDisabled,
    InputRefused(String),
    CaptureDisabled,
    /// A verb this compositor answers only in a mode it is not in, refused
    /// as a verb it does not know: `dmabuf` outside the dmabuf test mode.
    /// Carries the whole answer line, as the parser's refusal spells it.
    NoSuchRequest(&'static str),
    Report(String),
    NoSuchWindow(u64),
    /// Named a window that IS there and cannot be arranged: a portal dialog.
    /// Its own answer because "no window" would be a lie about a window the
    /// report had just listed, and a caller cannot fix what it is not told.
    NotArrangeable(u64),
    /// Named a window that cannot leave its family's workspace alone. Carries
    /// the family's ROOT, because that is the window the caller should have
    /// named: an answer that withholds it makes the caller read the report
    /// again, and one that names the immediate parent of a child two deep
    /// hands back a window that would be refused for the same reason.
    FollowsParent(u64, u64),
    /// Named a window whose family cannot move at all, because the root it
    /// follows is itself unarrangeable — a portal dialog can be a parent, and
    /// `Layout::float` has taken it out of the tree. Its own answer so the
    /// caller learns that in ONE refusal: pointing at the root and letting
    /// them discover it is refused too is a remedy that is not one.
    FamilyStuck(u64, u64),
}

/// Which kind of "no" a refused order is.
///
/// Asked about the key the CALLER named, deliberately, even though `reveal`
/// may have acted on a descendant of it: the refusal prints this key, and
/// describing a different window than the one it names would answer a
/// question nobody asked. The two cannot disagree today — `topmost_parented`
/// follows only a mapped, overlapping, tiled child, which is never the
/// floating case below — so this is a rule to keep rather than a bug to fix.
fn found(runtime: &Runtime, handle: u64, key: SurfaceKey, acted: bool) -> Result<Answer, String> {
    if acted {
        return Ok(Answer::Ok);
    }
    // Which kind of "no" this is. A portal dialog is on screen and in the
    // report, so telling a caller it does not exist would be false about the
    // one thing the caller can see.
    if runtime.is_floating(key) {
        return Ok(Answer::NotArrangeable(handle));
    }
    Ok(Answer::NoSuchWindow(handle))
}

/// The answer to one request: a status line, then any report or input receipt.
///
/// THREE statuses, not two. `error` is the request's fault and `unavailable`
/// is the compositor's, and a caller wants them apart for the same reason the
/// client's two exit codes are apart: one says fix the command and the other
/// says fix the session. A poisoned runtime and a paint that failed are the
/// compositor's, and answering them as refusals told a script to go and check
/// its spelling.
#[cfg(test)]
pub(crate) use tests::answer;

fn apply_input(
    runtime: &mut Runtime,
    request: Request,
    seat: &mut crate::input::AutomationSeat,
) -> Result<Answer, String> {
    let session = request.input_session().ok_or("not an input request")?;
    let action = match runtime.prepare_input_action(session) {
        Ok(action) => action,
        Err(crate::input::AutomationFailure::Refused(error)) => {
            return Ok(Answer::InputRefused(error));
        }
        Err(crate::input::AutomationFailure::Unavailable(error)) => return Err(error),
    };
    match request {
        Request::Key {
            time,
            code,
            pressed,
            ..
        } => seat.key(runtime, time, code, pressed)?,
        Request::ReleaseKeys { time, .. } => seat.release_keys(runtime, time)?,
        Request::Pointer { report, .. } => match seat.pointer(runtime, report) {
            Ok(()) => {}
            Err(crate::input::AutomationFailure::Refused(error)) => {
                return Ok(Answer::InputRefused(error));
            }
            Err(crate::input::AutomationFailure::Unavailable(error)) => return Err(error),
        },
        Request::ReleaseInput { time, .. } => seat.release_all(runtime, time)?,
        _ => return Err("not an input request".into()),
    }
    runtime.finish_input_action(action).map(Answer::Report)
}

fn apply_parsed(
    runtime: &Mutex<Runtime>,
    parsed: Result<Request, String>,
    seat: Option<&mut crate::input::AutomationSeat>,
    mut send: impl FnMut(&str) -> Result<(), ControlIo>,
) -> Result<(), ControlIo> {
    let request = match parsed {
        Ok(request) => request,
        Err(error) if error.is_empty() => return send(NO_MEMORY),
        Err(error) => {
            send("error ")?;
            send(&error)?;
            return send("\n");
        }
    };
    // A poisoned runtime is a compositor that has already lost; say so rather
    // than take this thread down after it.
    let outcome = match runtime.lock() {
        Ok(mut runtime) => match seat {
            Some(seat) if request.input_session().is_some() => {
                apply_input(&mut runtime, request, seat)
            }
            _ => apply(&mut runtime, request),
        },
        Err(poisoned) => {
            drop(poisoned);
            return send("unavailable compositor runtime is poisoned\n");
        }
    };
    // Each window reply names at most two 20-digit handles.
    let mut storage = [0; 128];
    let reply = match outcome {
        Ok(Answer::Ok) => "ok\n",
        Ok(Answer::NoticeBusy) => "unavailable desktop notice deferred\n",
        Ok(Answer::GpuStartFailed) => "unavailable GPU test worker could not start\n",
        Ok(Answer::GpuUnavailable) => {
            "unavailable GPU test needs an unlocked amdgpu session and runs once\n"
        }
        Ok(Answer::InputDisabled) => "error input automation is disabled\n",
        Ok(Answer::CaptureDisabled) => "error capture automation is disabled\n",
        Ok(Answer::NoSuchRequest(line)) => line,
        Ok(Answer::ApplicationsDisabled) => {
            "error application requests need the paired authority\n"
        }
        Ok(Answer::InputRefused(error)) => {
            send("error ")?;
            send(&error)?;
            return send("\n");
        }
        Ok(Answer::Report(report)) => {
            send("ok\n")?;
            return send(&report);
        }
        Ok(Answer::NoSuchWindow(handle)) => {
            allocation::format_into(&mut storage, format_args!("error no window @{handle}\n"))
                .unwrap_or(NO_MEMORY)
        }
        Ok(Answer::NotArrangeable(handle)) => allocation::format_into(
            &mut storage,
            format_args!("error window @{handle} is floating and cannot be arranged\n"),
        )
        .unwrap_or(NO_MEMORY),
        Ok(Answer::FollowsParent(child, family_root)) => allocation::format_into(
            &mut storage,
            format_args!("error window @{child} follows @{family_root}; send that one\n"),
        )
        .unwrap_or(NO_MEMORY),
        Ok(Answer::FamilyStuck(child, family_root)) => allocation::format_into(
            &mut storage,
            format_args!(
                "error window @{child} follows @{family_root}, which is floating and cannot be arranged\n"
            ),
        )
        .unwrap_or(NO_MEMORY),
        Err(error) if error.is_empty() => NO_MEMORY,
        Err(error) => {
            send("unavailable ")?;
            send(&error)?;
            return send("\n");
        }
    };
    send(reply)
}

fn take_diagnostic_card(runtime: &mut Runtime) -> Option<crate::drm::Diagnostic> {
    if runtime.session_locked() {
        return None;
    }
    runtime.diagnostic_card.take()
}

/// No runtime lock or client data reaches the process supervisor.
fn gpu_selftest(display: &crate::drm::Diagnostic) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    let mut path = std::env::current_exe()?;
    path.set_file_name("td-gpu-selftest");
    let mut child = Command::new(path)
        .env_clear()
        .stdin(Stdio::from(display.card.try_clone()?))
        .stdout(Stdio::piped())
        .spawn()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    eprintln!("TD-GPU-SELFTEST FAIL helper exited {status}");
                } else if let Err(error) = display.test_primary() {
                    eprintln!("TD-GPU-PRIMARY FAIL {error}");
                }
                return Ok(());
            }
            Ok(None) if start.elapsed() < Duration::from_secs(15) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            outcome => {
                eprintln!("TD-GPU-SELFTEST FAIL supervisor timeout or wait error {outcome:?}");
                let _ = child.kill();
                child.wait()?;
                return Ok(());
            }
        }
    }
}

/// Bind the control socket and answer it on a thread of its own.
///
/// A failure here is FATAL to the caller, which an earlier draft had the other
/// way round on the status bar's reasoning. The bar is a decoration; this is
/// an endpoint whose name the session hands to every program it starts.
/// `socket::remove_stale` already clears a socket nobody answers, so the only
/// way past it is a path something LIVE owns — and coming up anyway would
/// advertise that path through `TD_CONTROL_SOCKET` while the incumbent
/// answered on it, handing a caller someone else's report at exit 0.
pub fn serve(
    path: &Path,
    runtime: Arc<Mutex<Runtime>>,
    policy: SocketPolicy,
    authority: Option<crate::authority::Launcher>,
) -> Result<(), String> {
    socket::remove_stale(path, "control")?;
    let listener = UnixListener::bind(path)
        .map_err(|error| format!("bind control socket {}: {error}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(policy.mode()))
        .map_err(|error| format!("chmod control socket {}: {error}", path.display()))?;
    // `thread::Builder`, not `thread::spawn`: the latter panics when the OS
    // refuses a thread, and this crate does not panic.
    thread::Builder::new()
        .name("td-control".to_string())
        .spawn(move || {
            accept_with_input(
                listener.incoming(),
                &runtime,
                policy,
                None,
                false,
                authority.as_ref(),
            )
        })
        .map(|_| ())
        .map_err(|error| format!("start control listener {}: {error}", path.display()))
}

/// The disposable session owns the already-bound private endpoint. A retired
/// control worker ends that session instead of leaving readiness stale.
pub(crate) fn serve_headless(
    listener: UnixListener,
    runtime: Arc<Mutex<Runtime>>,
    input_control: bool,
    capture_control: bool,
    ended: std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    let completion = crate::headless::Completion::new(ended, "control");
    thread::Builder::new()
        .name("td-control".into())
        .spawn(move || {
            accept_with_input(
                listener.incoming(),
                &runtime,
                SocketPolicy::Private,
                input_control.then(crate::input::AutomationSeat::default),
                capture_control,
                None,
            );
            completion.report(Err("headless control listener retired".into()));
        })
        .map(|_| ())
        .map_err(|error| format!("start headless control listener: {error}"))
}

/// Takes the connections rather than the listener, so that a test can hand
/// it failed accepts and a caller it holds the other end of.
fn accept_with_input(
    connections: impl Iterator<Item = io::Result<UnixStream>>,
    runtime: &Mutex<Runtime>,
    policy: SocketPolicy,
    mut seat: Option<crate::input::AutomationSeat>,
    capture: bool,
    authority: Option<&crate::authority::Launcher>,
) {
    socket::serve_connections(connections, "control", |stream| {
        if policy.admit(&stream).is_err() {
            return Ok(());
        }
        // Serially, one caller at a time. A control request is a line and an
        // answer, every wait it can do is bounded, and the alternative is a
        // thread per caller whose only purpose would be to let two callers
        // reorder each other's orders.
        let admission = crate::allocation::Alloc::UNLIMITED;
        if let Err(error) = converse(
            &admission,
            stream,
            runtime,
            seat.as_mut(),
            capture,
            authority,
        ) {
            let _ = writeln!(io::stderr(), "td-compositor: control: {error}");
        }
        Ok(())
    });
}

const NO_MEMORY: &str = "unavailable out of memory\n";

#[derive(Debug)]
enum ControlIo {
    Reason(&'static str),
    Limit(usize),
    Io(&'static str, ErrorKind),
}

impl std::fmt::Display for ControlIo {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Reason(reason) => out.write_str(reason),
            Self::Limit(limit) => write!(out, "control request exceeds {limit} bytes"),
            Self::Io(operation, kind) => write!(out, "{operation}: {kind}"),
        }
    }
}

fn converse(
    admission: &crate::allocation::Alloc,
    mut stream: UnixStream,
    runtime: &Mutex<Runtime>,
    seat: Option<&mut crate::input::AutomationSeat>,
    capture: bool,
    authority: Option<&crate::authority::Launcher>,
) -> Result<(), ControlIo> {
    // One deadline for the whole exchange. The socket timeouts stay, because
    // they are what unblocks a single stalled syscall; the deadline is what
    // bounds a caller whose every syscall returns promptly and slowly.
    let deadline = Instant::now()
        .checked_add(IO_TIMEOUT)
        .ok_or(ControlIo::Reason("control deadline is beyond the clock"))?;
    // A request that could not be READ is answered too, not just dropped: a
    // caller whose line was too long otherwise sees an empty answer and has to
    // guess between "the compositor refused me" and "there was no compositor".
    // Its fault, so `error` — the limit and the encoding are both the caller's
    // to get right — and the write below is bounded by the same deadline, so
    // answering a caller still mid-flood cannot park this thread.
    let mut storage = [0; GRANT_REQUEST_LIMIT + 1];
    let line = match read_request(&mut stream, deadline, &mut storage) {
        Ok(line) => line,
        Err(error) => {
            let reason = allocation::format_into(&mut storage, format_args!("error {error}\n"))
                .unwrap_or(NO_MEMORY);
            return write_before(&mut stream, reason.as_bytes(), deadline);
        }
    };
    let request = Request::parse_in(admission, line);
    if capture
        && matches!(
            request,
            Ok(Request::Capture | Request::Observe | Request::ObserveClient { .. })
        )
    {
        let outcome = match runtime.lock() {
            Err(poisoned) => {
                drop(poisoned);
                return write_before(
                    &mut stream,
                    b"unavailable compositor runtime is poisoned\n",
                    deadline,
                );
            }
            Ok(mut runtime) => {
                if request == Ok(Request::Capture) {
                    runtime.capture_public_ppm()
                } else if let Ok(Request::ObserveClient { session, window }) = request {
                    runtime
                        .observe_client(session, window)
                        .map(String::into_bytes)
                } else {
                    runtime.observe_output().map(String::into_bytes)
                }
            }
        };
        return match outcome {
            Ok(body) => {
                write_before(&mut stream, b"ok\n", deadline)?;
                write_before(&mut stream, &body, deadline)
            }
            Err(error) if error.is_empty() => {
                write_before(&mut stream, NO_MEMORY.as_bytes(), deadline)
            }
            Err(error) => {
                write_before(&mut stream, b"unavailable ", deadline)?;
                write_before(&mut stream, error.as_bytes(), deadline)?;
                write_before(&mut stream, b"\n", deadline)
            }
        };
    }
    // An application request is answered beside the authority, never
    // under the runtime lock while it waits; without one, `apply` refuses.
    if let (
        Ok(
            request @ (Request::Application { .. }
            | Request::Launch(_)
            | Request::Grants { .. }
            | Request::Grant { .. }
            | Request::Revoke { .. }
            | Request::Network { .. }),
        ),
        Some(authority),
    ) = (&request, authority)
    {
        let reply = application_answer_in(admission, runtime, authority, *request, deadline)
            .unwrap_or(Cow::Borrowed(NO_MEMORY));
        return write_before(&mut stream, reply.as_bytes(), deadline);
    }
    apply_parsed(runtime, request, seat, |part| {
        write_before(&mut stream, part.as_bytes(), deadline)
    })
}

/// How long an application request waits for the authority worker's
/// answer at most. Root answers at once and the worker takes the request
/// within a turn of its loop; the conversation's deadline still bounds it,
/// less a margin for writing the answer.
const AUTHORITY_WAIT: Duration = Duration::from_secs(3);
/// A grant request's: root waits up to three seconds for the table's
/// writer before it answers, so this is that and a margin, which the
/// conversation's five seconds less `ANSWER_MARGIN` still bound.
const GRANT_AUTHORITY_WAIT: Duration = Duration::from_secs(4);
const ANSWER_MARGIN: Duration = Duration::from_millis(500);

// Completed actions must not need another reservation to acknowledge them.
type ApplicationReply = Result<Cow<'static, str>, allocation::FormatError>;

fn application_text(admission: &Alloc, args: std::fmt::Arguments<'_>) -> ApplicationReply {
    allocation::format_in(admission, args).map(Cow::Owned)
}

fn application_answer_in(
    admission: &crate::allocation::Alloc,
    runtime: &Mutex<Runtime>,
    authority: &crate::authority::Launcher,
    request: Request,
    deadline: Instant,
) -> ApplicationReply {
    match request {
        Request::Launch(name) => launch_answer_in(admission, runtime, authority, name.as_str()),
        Request::Application { verb, name } => {
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .saturating_sub(ANSWER_MARGIN)
                .min(AUTHORITY_WAIT);
            let queued = allocation::string_in(admission, name.as_str())
                .map_err(|_| allocation::FormatError::Allocation)?;
            let answer = match authority.cache(verb, queued) {
                Ok(answer) => answer.recv_timeout(wait),
                Err(error) => {
                    return application_text(admission, format_args!("unavailable {error}\n"))
                }
            };
            match answer {
                Ok(answer) => cache_answer_in(admission, name.as_str(), answer),
                // Sent or not, root may have started it: its status says.
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(Cow::Borrowed(
                    "unavailable the program authority did not answer in time\n",
                )),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Ok(Cow::Borrowed(
                    "unavailable the program authority is unavailable\n",
                )),
            }
        }
        request => {
            let grant = match request.grant_request_in(admission) {
                Ok(Some(grant)) => grant,
                Ok(None) => return Ok(Cow::Borrowed("unavailable not an application request\n")),
                Err(_) => return Err(allocation::FormatError::Allocation),
            };
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .saturating_sub(ANSWER_MARGIN)
                .min(GRANT_AUTHORITY_WAIT);
            let answer = match authority.grants(grant) {
                Ok(answer) => answer.recv_timeout(wait),
                Err(error) => {
                    return application_text(admission, format_args!("unavailable {error}\n"))
                }
            };
            match answer {
                Ok(answer) => grant_answer_in(admission, answer),
                // Sent or not, root may have changed the table: a listing
                // says.
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(Cow::Borrowed(
                    "unavailable the program authority did not answer in time\n",
                )),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Ok(Cow::Borrowed(
                    "unavailable the program authority is unavailable\n",
                )),
            }
        }
    }
}

/// Root's answer to a grant request as the control socket gives it: a
/// listing's `network<TAB>off|host` line for a sandbox, then its
/// `ACCESS<TAB>DIRECTORY` lines, or what a change did, one word; the
/// writer's refusal is an `error` with its reason.
fn grant_answer_in(admission: &Alloc, answer: GrantAnswer) -> ApplicationReply {
    let line = match answer {
        GrantAnswer::Listed { network, rows } => {
            let header = match network {
                None => "ok\n",
                Some(GrantNetwork::Off) => "ok\nnetwork\toff\n",
                Some(GrantNetwork::Host) => "ok\nnetwork\thost\n",
            };
            let mut body = allocation::format_in(admission, format_args!("{header}"))?;
            for (access, path) in rows {
                allocation::write_fmt_in(
                    admission,
                    &mut body,
                    format_args!("{}\t{path}\n", access.word()),
                )?;
            }
            return Ok(Cow::Owned(body));
        }
        GrantAnswer::Done(outcome) => match outcome {
            GrantOutcome::Added => "ok\nadded\n",
            GrantOutcome::Changed => "ok\nchanged\n",
            GrantOutcome::Unchanged => "ok\nunchanged\n",
            GrantOutcome::Revoked => "ok\nrevoked\n",
        },
        GrantAnswer::Refused(reason) => {
            return application_text(admission, format_args!("error {reason}\n"))
        }
        GrantAnswer::Unstarted => "unavailable root could not run the grant table's writer\n",
        GrantAnswer::Live => "error a live session grants nothing\n",
        GrantAnswer::Moved => "unavailable the grants changed while they were read; ask again\n",
        GrantAnswer::Unfinished => "unavailable the grants took too long to read\n",
    };
    Ok(Cow::Borrowed(line))
}

/// A table application's card activation, asked by name: raise its window,
/// or, once root says it is installed, have root start its unit and show
/// the launch on the bar, as the card's row would.
fn launch_answer_in(
    admission: &Alloc,
    runtime: &Mutex<Runtime>,
    authority: &crate::authority::Launcher,
    name: &str,
) -> ApplicationReply {
    let Ok(mut runtime) = runtime.lock() else {
        return Ok(Cow::Borrowed(
            "unavailable compositor runtime is poisoned\n",
        ));
    };
    if runtime.launcher_row(name).is_none() {
        return application_text(
            admission,
            format_args!("error {name} has no launcher entry\n"),
        );
    }
    // The card cannot be pressed behind the lock surface either.
    if runtime.session_locked() {
        return Ok(Cow::Borrowed("error the session is locked\n"));
    }
    let mut sent = Ok(());
    let outcome = match runtime.activate_application(name) {
        Ok(true) => Ok(()),
        // A launch never installs (td-software/DESIGN.md §4.1), and the
        // card shows no application before root's first answer.
        Ok(false) => match runtime.application_installed(name) {
            Some(Some(false)) => {
                return application_text(
                    admission,
                    format_args!("error {name} is not installed; install it in td-software\n"),
                )
            }
            // Root has not answered, or its row is settling.
            None => {
                return application_text(
                    admission,
                    format_args!(
                    "unavailable root has not said whether {name} is installed; ask again shortly\n"
                ),
                )
            }
            Some(_) => {
                let queued = allocation::string_in(admission, name)
                    .map_err(|_| allocation::FormatError::Allocation)?;
                runtime.launch_application(name, || {
                    sent = authority.queue_supervised(crate::authority::Supervised::Start(queued));
                    sent.map_err(|reason| {
                        allocation::string_in(admission, reason).unwrap_or_default()
                    })
                })
            }
        },
        Err(error) => Err(error),
    };
    // `ok` is the card's press handled: a window raised, `0d` queued, or
    // a pending launch joined.
    match outcome.as_ref().map_err(String::as_str).and(sent) {
        Ok(()) => Ok(Cow::Borrowed("ok\n")),
        Err("") => Err(allocation::FormatError::Allocation),
        Err(error) => application_text(admission, format_args!("unavailable {error}\n")),
    }
}

/// Root's answer as the control socket gives it: `ok` for a started
/// operation, or a status's body, `operation=`, `last=` and `record=`
/// lines and then td-app's record as root relayed it.
fn cache_answer_in(admission: &Alloc, name: &str, answer: CacheAnswer) -> ApplicationReply {
    let status = match answer {
        CacheAnswer::Started => return Ok(Cow::Borrowed("ok\n")),
        CacheAnswer::Busy => {
            return application_text(
                admission,
                format_args!("error an operation on {name} is already running\n"),
            )
        }
        CacheAnswer::Unstarted => {
            return Ok(Cow::Borrowed(
                "unavailable root could not start the operation\n",
            ))
        }
        CacheAnswer::Live => {
            return Ok(Cow::Borrowed(
                "error a live session installs no applications\n",
            ))
        }
        CacheAnswer::Full => {
            return Ok(Cow::Borrowed(
                "unavailable root is following too many applications; ask again shortly\n",
            ))
        }
        CacheAnswer::Unread => {
            return application_text(
                admission,
                format_args!(
                    "unavailable root is reading {name}'s status first; ask again shortly\n"
                ),
            )
        }
        CacheAnswer::Status(status) => status,
    };
    let mut body = allocation::format_in(
        admission,
        format_args!(
            "ok\noperation={}\n",
            status.operation.map_or("none", CacheVerb::word)
        ),
    )?;
    let mut append =
        |args: std::fmt::Arguments<'_>| allocation::write_fmt_in(admission, &mut body, args);
    match &status.last {
        None => append(format_args!("last=none\n"))?,
        Some((verb, None)) => append(format_args!("last={}\tok\n", verb.word()))?,
        Some((verb, Some(reason))) => {
            append(format_args!("last={}\tfailed\t{reason}\n", verb.word()))?;
        }
    }
    let (state, record) = match &status.record {
        CacheRecord::Unread => ("unread", ""),
        CacheRecord::Current(record) => ("current", record.as_str()),
        CacheRecord::Older(record) => ("older", record.as_str()),
        CacheRecord::Failed => ("failed", ""),
    };
    append(format_args!("record={state}\n{record}"))?;
    Ok(Cow::Owned(body))
}

/// Read one line, bounded in BYTES by `request_limit` and in TIME by
/// `deadline`. Ends at the first newline or at end of input, so a caller that
/// writes its request and shuts down is answered exactly as one that
/// terminates its request.
fn read_request<'a>(
    stream: &mut UnixStream,
    deadline: Instant,
    storage: &'a mut [u8; GRANT_REQUEST_LIMIT + 1],
) -> Result<&'a str, ControlIo> {
    // A full line still needs one byte to distinguish newline from overflow.
    let mut used = 0usize;
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|time| !time.is_zero())
            .ok_or(ControlIo::Reason("control request timed out"))?;
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|error| ControlIo::Io("set control read timeout", error.kind()))?;
        let chunk = storage
            .get_mut(used..)
            .ok_or(ControlIo::Limit(GRANT_REQUEST_LIMIT))?;
        match stream.read(chunk) {
            Ok(0) => break,
            Ok(count) => {
                let read = chunk
                    .get(..count)
                    .ok_or(ControlIo::Limit(GRANT_REQUEST_LIMIT))?;
                let end = read.iter().position(|byte| *byte == b'\n');
                used += end.unwrap_or(count);
                let line = storage
                    .get(..used)
                    .ok_or(ControlIo::Limit(GRANT_REQUEST_LIMIT))?;
                let limit = request_limit(line);
                if used > limit {
                    return Err(ControlIo::Limit(limit));
                }
                if end.is_some() {
                    break;
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(ControlIo::Io("read control request", error.kind())),
        }
    }
    let line = storage
        .get(..used)
        .ok_or(ControlIo::Limit(GRANT_REQUEST_LIMIT))?;
    std::str::from_utf8(line).map_err(|_| ControlIo::Reason("control request is not UTF-8"))
}

/// Write the answer under the same deadline. Not `write_all`, which loops over
/// partial writes with no bound of its own: a caller reading one byte at a
/// time would keep every single write fast and the whole answer endless.
pub(crate) fn write_answer(
    stream: &mut UnixStream,
    answer: &[u8],
    deadline: Instant,
) -> Result<(), String> {
    write_before(stream, answer, deadline).map_err(|error| {
        let admission = Alloc::UNLIMITED;
        allocation::format_in(&admission, format_args!("{error}")).unwrap_or_default()
    })
}

fn write_before(
    stream: &mut UnixStream,
    answer: &[u8],
    deadline: Instant,
) -> Result<(), ControlIo> {
    let mut written = 0;
    while written < answer.len() {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|time| !time.is_zero())
            .ok_or(ControlIo::Reason("control answer timed out"))?;
        stream
            .set_write_timeout(Some(remaining))
            .map_err(|error| ControlIo::Io("set control write timeout", error.kind()))?;
        let Some(rest) = answer.get(written..) else {
            break;
        };
        match stream.write(rest) {
            Ok(0) => return Err(ControlIo::Reason("control answer went nowhere")),
            Ok(count) => written = written.saturating_add(count),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(ControlIo::Io("write control answer", error.kind())),
        }
    }
    Ok(())
}

/// The client half: `td-ctl`. Connect, say one thing, print what comes back.
///
/// The exit status is the answer's status line, so a script can branch on it
/// without reading the text — which is the whole reason the status is a line
/// of its own rather than a word in front of the report.
pub fn ask_in(
    admission: &crate::allocation::Alloc,
    path: &Path,
    request: Request,
) -> Result<String, ControlFailure> {
    let mut storage = [0; GRANT_REQUEST_LIMIT];
    let line = crate::allocation::format_into(&mut storage, format_args!("{request}\n"))
        .map_err(|_| ControlFailure::Refused("control request exceeds its wire bound".into()))?;
    if matches!(
        request,
        Request::ClipboardArm { .. } | Request::Clipboard { .. }
    ) {
        let answer = ask_bounded(admission, path, line.as_bytes(), REQUEST_LIMIT)?;
        return take_answer_body(answer, |bytes| decode_clipboard_record(bytes, request));
    }
    if let Request::ObserveClient { session, window } = request {
        let answer = ask_bounded(admission, path, line.as_bytes(), REQUEST_LIMIT)?;
        return take_answer_body(answer, |bytes| {
            decode_client_observation(bytes, session, window)
        });
    }
    if request.input_session().is_some() {
        return ask_input(admission, path, request, line);
    }
    if request == Request::Dmabuf {
        let answer = ask_bounded(admission, path, b"dmabuf\n", DMABUF_LIMIT)?;
        return take_answer_body(answer, decode_dmabuf_report);
    }
    if request == Request::LockState {
        let answer = ask_bounded(admission, path, b"lock-state\n", REQUEST_LIMIT)?;
        return take_answer_body(answer, decode_lock_state);
    }
    if request == Request::ResumeState {
        let answer = ask_bounded(admission, path, b"resume-state\n", REQUEST_LIMIT)?;
        return take_answer_body(answer, decode_resume_state);
    }
    if request == Request::GpuStats {
        let answer = ask_bounded(admission, path, line.as_bytes(), REQUEST_LIMIT)?;
        return take_answer_body(answer, |bytes| decode_gpu_stats_in(admission, bytes));
    }
    if let Some((verb, kind, _, _)) = request.grant_parts() {
        let answer = ask_bounded(admission, path, line.as_bytes(), GRANTS_LIMIT)?;
        return decode_grant_answer_in(admission, answer, kind, verb);
    }
    if let Request::Application {
        verb: CacheVerb::Status,
        ..
    } = request
    {
        let answer = ask_bounded(admission, path, line.as_bytes(), APPLICATION_STATUS_LIMIT)?;
        return take_answer_body(answer, decode_application_status);
    }
    let answer = crate::allocation::with_capacity_in(admission, b"ok\n".len())
        .map_err(|_| ControlFailure::OutOfMemory)?;
    let mut stream = UnixStream::connect(path).map_err(|error| {
        ControlFailure::Unreachable(format!(
            "connect control socket {}: {error}",
            path.display()
        ))
    })?;
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .and_then(|()| stream.set_write_timeout(Some(IO_TIMEOUT)))
        .map_err(|error| ControlFailure::Unreachable(format!("set control timeout: {error}")))?;
    stream
        .write_all(line.as_bytes())
        .map_err(|error| ControlFailure::Unreachable(format!("write control request: {error}")))?;
    let answer = read_answer(admission, &mut stream, answer)?;
    let mut answer = String::from_utf8(answer)
        .map_err(|_| ControlFailure::Unreachable("control answer is not UTF-8".to_string()))?;
    let size = split_answer_body(&answer, matches!(request, Request::Layout))?.len();
    answer.drain(..answer.len() - size);
    Ok(answer)
}

fn take_answer_body(
    answer: Vec<u8>,
    decode: impl FnOnce(&[u8]) -> Result<&str, ControlFailure>,
) -> Result<String, ControlFailure> {
    let size = decode(&answer)?.len();
    let mut answer = String::from_utf8(answer)
        .map_err(|_| ControlFailure::Unreachable("control answer is not UTF-8".into()))?;
    answer.drain(..answer.len() - size);
    Ok(answer)
}

/// A status answer's bound: its three lines and td-app's record, with
/// room.
const APPLICATION_STATUS_LIMIT: usize = 8192;

/// A grant answer's bound: every directory row an account holds at the
/// longest path, with room.
const GRANTS_LIMIT: usize = 40 * 1024;

/// A grant answer's body: a listing's `network<TAB>off|host` line for a
/// sandbox and none for an application, then its `ro|rw<TAB>DIRECTORY`
/// lines, or the one word saying what a change did; an `error` is the
/// writer's refusal.
fn decode_grant_answer_in(
    admission: &crate::allocation::Alloc,
    answer: Vec<u8>,
    kind: GrantKind,
    verb: GrantVerb,
) -> Result<String, ControlFailure> {
    let bad = || ControlFailure::Unreachable("malformed grant answer".into());
    let mut text = String::from_utf8(answer).map_err(|_| bad())?;
    let Some(body) = text.strip_prefix("ok\n") else {
        return split_answer_body(&text, false).and_then(|_| Err(bad()));
    };
    // A sandbox's listing begins with its network, whose line is shown as
    // it came; an application's has none.
    let (network, rows) = match (kind, verb) {
        (GrantKind::Sandbox, GrantVerb::List) => ["network\toff\n", "network\thost\n"]
            .into_iter()
            .find_map(|line| Some(line).zip(body.strip_prefix(line)))
            .ok_or_else(bad)?,
        _ => ("", body),
    };
    let shaped = match verb {
        GrantVerb::List => rows.split_terminator('\n').all(|line| {
            ["ro\t", "rw\t"].iter().any(|access| {
                line.strip_prefix(access)
                    .is_some_and(|path| !path.is_empty())
            })
        }),
        GrantVerb::Grant(_) => ["added\n", "changed\n", "unchanged\n"].contains(&body),
        GrantVerb::Revoke => body == "revoked\n",
        GrantVerb::Network(_) => ["changed\n", "unchanged\n"].contains(&body),
    };
    if !shaped || !(rows.is_empty() || rows.ends_with('\n')) {
        return Err(bad());
    }
    if verb != GrantVerb::List
        || rows.split_terminator('\n').all(|line| {
            line.split_once('\t')
                .is_some_and(|(_, path)| !path.chars().any(hidden))
        })
    {
        text.drain(.."ok\n".len());
        return Ok(text);
    }
    // Only a row root's own validator refuses, held inert, can carry
    // one; each line, tab and newline aside, is shown as td-software
    // shows it (td-software-model/src/grants.rs, `shown`).
    let mut shown = String::new();
    crate::allocation::reserve_string_in(admission, &mut shown, body.len())
        .map_err(|_| ControlFailure::OutOfMemory)?;
    crate::allocation::push_str_in(admission, &mut shown, network)
        .map_err(|_| ControlFailure::OutOfMemory)?;
    for line in rows.split_terminator('\n') {
        let (access, path) = line.split_once('\t').ok_or_else(bad)?;
        shown.push_str(access);
        shown.push('\t');
        shown.extend(path.chars().map(|c| if hidden(c) { '?' } else { c }));
        shown.push('\n');
    }
    Ok(shown)
}

/// A control character, or one that reorders or hides the text around
/// it: what a grant's directory never holds once root's validator
/// admitted it.
pub(crate) fn hidden(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{061C}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

/// A status answer's body: the `operation=` line onward, newline-ended.
fn decode_application_status(answer: &[u8]) -> Result<&str, ControlFailure> {
    let bad = || ControlFailure::Unreachable("malformed application status".into());
    let text = std::str::from_utf8(answer).map_err(|_| bad())?;
    let Some(body) = text.strip_prefix("ok\n") else {
        return split_answer_body(text, false).and_then(|_| Err(bad()));
    };
    if !body.starts_with("operation=") || !body.ends_with('\n') {
        return Err(bad());
    }
    Ok(body)
}

fn ask_input(
    admission: &crate::allocation::Alloc,
    path: &Path,
    request: Request,
    line: &str,
) -> Result<String, ControlFailure> {
    let session = request
        .input_session()
        .ok_or_else(|| ControlFailure::Refused("not an input request".into()))?;
    let answer = ask_bounded(admission, path, line.as_bytes(), REQUEST_LIMIT)?;
    take_answer_body(answer, |bytes| decode_input_receipt(bytes, session))
}

fn decode_input_receipt(answer: &[u8], expected_session: u128) -> Result<&str, ControlFailure> {
    let bad = || ControlFailure::Unreachable("malformed input receipt".into());
    if answer.len() > REQUEST_LIMIT {
        return Err(bad());
    }
    let text = std::str::from_utf8(answer).map_err(|_| bad())?;
    let Some(body) = text.strip_prefix("ok\n") else {
        return split_answer_body(text, false).and_then(|_| Err(bad()));
    };
    let line = body.strip_suffix('\n').ok_or_else(bad)?;
    let (session, action) = line
        .strip_prefix("td-action-v1 session=")
        .and_then(|line| line.split_once(" action="))
        .ok_or_else(bad)?;
    let session = parse_session(session).ok_or_else(bad)?;
    if session != expected_session {
        return Err(ControlFailure::Unreachable(
            "input receipt belongs to another session".into(),
        ));
    }
    if parse_counter(action).is_none_or(|action| action == 0) {
        return Err(bad());
    }
    Ok(body)
}

/// Binary capture has its own bounded decoder, never the text-report reader.
pub fn ask_capture(
    admission: &crate::allocation::Alloc,
    path: &Path,
) -> Result<Vec<u8>, ControlFailure> {
    let mut answer = ask_bounded(admission, path, b"capture\n", MAX_CAPTURE_BYTES)?;
    let ppm_len = decode_capture(&answer)?.len();
    // The subtraction bounds the drain by len, without a second allocation.
    let prefix = answer.len().saturating_sub(ppm_len);
    answer.drain(..prefix);
    Ok(answer)
}

pub fn ask_observe(
    admission: &crate::allocation::Alloc,
    path: &Path,
) -> Result<String, ControlFailure> {
    let answer = ask_bounded(admission, path, b"observe\n", REQUEST_LIMIT)?;
    let mut text = String::from_utf8(answer)
        .map_err(|_| ControlFailure::Unreachable("observation reply is not UTF-8".into()))?;
    let Some(body) = text.strip_prefix("ok\ntd-output-v1 ") else {
        return split_answer_body(&text, false).and_then(|_| {
            Err(ControlFailure::Unreachable(
                "observation reply has no identity".into(),
            ))
        });
    };
    decode_observation(body)?;
    text.drain(.."ok\n".len());
    Ok(text)
}

fn decode_observation(body: &str) -> Result<(), ControlFailure> {
    let bad = || ControlFailure::Unreachable("malformed observation reply".into());
    let line = body.strip_suffix('\n').ok_or_else(bad)?;
    let (stamp, current) = line.rsplit_once(" current=").ok_or_else(bad)?;
    let stamp = decode_output_stamp(stamp)?;
    if !matches!(current, "yes" | "no") || (current == "yes" && stamp.output == 0) {
        return Err(bad());
    }
    Ok(())
}

/// A `dmabuf` answer's bound: a short fixed record per window, each with an
/// app id of at most `TITLE_LIMIT` characters, with room.
const DMABUF_LIMIT: usize = 64 * 1024;
/// What every boot but the dmabuf test boot answers `dmabuf`: the parser's
/// own refusal of a verb it does not know.
const DMABUF_UNKNOWN: &str = "error no such request 'dmabuf'; try 'help'\n";

/// A `dmabuf` answer's body: its count line, then exactly that many
/// `dmabuf-window` records, each a whole line; an `error` or
/// `unavailable` is the compositor's refusal.
fn decode_dmabuf_report(answer: &[u8]) -> Result<&str, ControlFailure> {
    let bad = || ControlFailure::Unreachable("malformed dmabuf report".into());
    let text = std::str::from_utf8(answer).map_err(|_| bad())?;
    let Some(body) = text.strip_prefix("ok\n") else {
        return split_answer_body(text, false).and_then(|_| Err(bad()));
    };
    if !body.ends_with('\n') {
        return Err(bad());
    }
    let mut lines = body.lines();
    let promised: usize = lines
        .next()
        .and_then(|line| line.strip_prefix("dmabuf windows="))
        .and_then(|count| count.parse().ok())
        .ok_or_else(bad)?;
    let mut carried = 0usize;
    for line in lines {
        if !line.starts_with("dmabuf-window ") {
            return Err(bad());
        }
        carried += 1;
    }
    if carried != promised {
        return Err(bad());
    }
    Ok(body)
}

/// `lock-state`'s answer: exactly one of its two words, or the status.
fn decode_lock_state(answer: &[u8]) -> Result<&str, ControlFailure> {
    let bad = || ControlFailure::Unreachable("malformed lock-state reply".into());
    let text = std::str::from_utf8(answer).map_err(|_| bad())?;
    match text.strip_prefix("ok\n") {
        Some(body @ ("locked\n" | "unlocked\n")) => Ok(body),
        Some(_) => Err(bad()),
        None => split_answer_body(text, false).and_then(|_| Err(bad())),
    }
}

/// `resume-state`'s answer: `resumes N frames M` with two decimal
/// counts, or the status.
fn decode_resume_state(answer: &[u8]) -> Result<&str, ControlFailure> {
    let bad = || ControlFailure::Unreachable("malformed resume-state reply".into());
    let text = std::str::from_utf8(answer).map_err(|_| bad())?;
    let Some(body) = text.strip_prefix("ok\n") else {
        return split_answer_body(text, false).and_then(|_| Err(bad()));
    };
    let count = |word: &str| parse_counter(word).is_some();
    let fields = body
        .strip_suffix('\n')
        .and_then(|line| line.strip_prefix("resumes "))
        .and_then(|rest| rest.split_once(" frames "));
    match fields {
        Some((resumes, frames)) if count(resumes) && count(frames) => Ok(body),
        _ => Err(bad()),
    }
}

fn decode_gpu_stats_in<'a>(
    admission: &crate::allocation::Alloc,
    answer: &'a [u8],
) -> Result<&'a str, ControlFailure> {
    let bad = || match crate::allocation::string_in(admission, "malformed gpu-stats reply") {
        Ok(message) => ControlFailure::Unreachable(message),
        Err(_) => ControlFailure::OutOfMemory,
    };
    let text = std::str::from_utf8(answer).map_err(|_| bad())?;
    let Some(body) = text.strip_prefix("ok\n") else {
        return split_answer_body(text, false).and_then(|_| Err(bad()));
    };
    let mut lines = body.strip_suffix('\n').ok_or_else(bad)?.split('\n');
    for (name, _) in crate::gpu::Stats::default().fields() {
        let (field, word) = lines
            .next()
            .and_then(|line| line.split_once('='))
            .ok_or_else(bad)?;
        let value = parse_counter(word).ok_or_else(bad)?;
        if field != name || (name == "disabled" && value > 1) {
            return Err(bad());
        }
    }
    lines.next().is_none().then_some(body).ok_or_else(bad)
}

fn decode_clipboard_record(answer: &[u8], request: Request) -> Result<&str, ControlFailure> {
    let bad = || ControlFailure::Unreachable("malformed clipboard hold reply".into());
    if answer.len() > REQUEST_LIMIT {
        return Err(bad());
    }
    let text = std::str::from_utf8(answer).map_err(|_| bad())?;
    let Some(body) = text.strip_prefix("ok\n") else {
        return split_answer_body(text, false).and_then(|_| Err(bad()));
    };
    let mut fields = body.strip_suffix('\n').ok_or_else(bad)?.split(' ');
    if fields.next() != Some("td-clipboard-v1") {
        return Err(bad());
    }
    let session = fields
        .next()
        .and_then(|s| s.strip_prefix("session="))
        .and_then(parse_session)
        .ok_or_else(bad)?;
    let hold = fields
        .next()
        .and_then(|s| s.strip_prefix("hold="))
        .and_then(parse_counter)
        .filter(|n| *n > 0)
        .ok_or_else(bad)?;
    let window = fields
        .next()
        .and_then(|s| s.strip_prefix("window="))
        .and_then(|s| window(Some(s), "clipboard").ok())
        .ok_or_else(bad)?;
    let state = fields
        .next()
        .and_then(|s| s.strip_prefix("state="))
        .ok_or_else(bad)?;
    if fields.next().is_some()
        || !matches!(
            state,
            "armed" | "held" | "released" | "dropped" | "expired" | "invalidated" | "failed"
        )
    {
        return Err(bad());
    }
    let matches_request = match request {
        Request::ClipboardArm {
            session: expected,
            window: target,
        } => session == expected && window == target && state == "armed",
        Request::Clipboard {
            session: expected,
            hold: target,
            action,
        } => {
            session == expected
                && hold == target
                && match action {
                    ClipboardAction::Status => true,
                    ClipboardAction::Release => state == "released",
                    ClipboardAction::Drop => state == "dropped",
                }
        }
        _ => false,
    };
    if !matches_request {
        return Err(bad());
    }
    Ok(body)
}

fn decode_client_observation(
    answer: &[u8],
    expected_session: u128,
    expected_window: u64,
) -> Result<&str, ControlFailure> {
    let bad = || ControlFailure::Unreachable("malformed client observation".into());
    if answer.len() > REQUEST_LIMIT {
        return Err(bad());
    }
    let text = std::str::from_utf8(answer).map_err(|_| bad())?;
    let Some(body) = text.strip_prefix("ok\n") else {
        return split_answer_body(text, false).and_then(|_| Err(bad()));
    };
    let mut fields = body.strip_suffix('\n').ok_or_else(bad)?.split(' ');
    if fields.next() != Some("td-client-v1") {
        return Err(bad());
    }
    let session = fields
        .next()
        .and_then(|s| s.strip_prefix("session="))
        .and_then(parse_session)
        .ok_or_else(bad)?;
    let window = fields
        .next()
        .and_then(|s| s.strip_prefix("window="))
        .and_then(|s| window(Some(s), "observe-client").ok())
        .ok_or_else(bad)?;
    fields
        .next()
        .and_then(|s| s.strip_prefix("client="))
        .and_then(parse_counter)
        .filter(|n| *n > 0)
        .ok_or_else(bad)?;
    let commit = fields
        .next()
        .and_then(|s| s.strip_prefix("commit="))
        .and_then(parse_counter)
        .ok_or_else(bad)?;
    let output = fields
        .next()
        .and_then(|s| s.strip_prefix("output="))
        .and_then(parse_counter)
        .ok_or_else(bad)?;
    let current = fields
        .next()
        .and_then(|s| s.strip_prefix("current="))
        .ok_or_else(bad)?;
    if !matches!(current, "yes" | "no")
        || fields.next().is_some()
        || (current == "yes" && (commit == 0 || output == 0))
    {
        return Err(bad());
    }
    if session != expected_session || window != expected_window {
        return Err(ControlFailure::Unreachable(
            "client observation belongs to another session or window".into(),
        ));
    }
    Ok(body)
}

fn ask_bounded(
    admission: &crate::allocation::Alloc,
    path: &Path,
    request: &[u8],
    limit: usize,
) -> Result<Vec<u8>, ControlFailure> {
    // Reserve the successful mutation receipt before sending the request.
    let answer = crate::allocation::with_capacity_in(admission, limit.min(REQUEST_LIMIT))
        .map_err(|_| ControlFailure::OutOfMemory)?;
    let mut stream = UnixStream::connect(path).map_err(|error| {
        ControlFailure::Unreachable(format!(
            "connect control socket {}: {error}",
            path.display()
        ))
    })?;
    let deadline = Instant::now()
        .checked_add(IO_TIMEOUT)
        .ok_or_else(|| ControlFailure::Unreachable("control reply deadline overflow".into()))?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .and_then(|()| stream.write_all(request))
        .map_err(|error| ControlFailure::Unreachable(format!("write control request: {error}")))?;
    read_bounded(admission, &mut stream, deadline, limit, answer)
}

fn read_bounded(
    admission: &crate::allocation::Alloc,
    stream: &mut UnixStream,
    deadline: Instant,
    limit: usize,
    mut answer: Vec<u8>,
) -> Result<Vec<u8>, ControlFailure> {
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|time| !time.is_zero())
            .ok_or_else(|| ControlFailure::Unreachable("control reply deadline expired".into()))?;
        stream.set_read_timeout(Some(remaining)).map_err(|error| {
            ControlFailure::Unreachable(format!("set control reply timeout: {error}"))
        })?;
        let count = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(ControlFailure::Unreachable(format!(
                    "read control reply: {error}"
                )));
            }
        };
        if answer
            .len()
            .checked_add(count)
            .is_none_or(|length| length > limit)
        {
            return Err(ControlFailure::Unreachable(
                "control reply exceeds byte limit".into(),
            ));
        }
        let bytes = chunk.get(..count).ok_or_else(|| {
            ControlFailure::Unreachable("invalid control reply read count".into())
        })?;
        crate::allocation::extend_from_slice_in(admission, &mut answer, bytes)
            .map_err(|_| ControlFailure::OutOfMemory)?;
    }
    Ok(answer)
}

fn decode_capture(answer: &[u8]) -> Result<&[u8], ControlFailure> {
    let bad = || ControlFailure::Unreachable("malformed or incomplete capture reply".into());
    if answer.len() > MAX_CAPTURE_BYTES {
        return Err(bad());
    }
    let Some(ppm) = answer.strip_prefix(b"ok\n") else {
        if answer.len() <= REQUEST_LIMIT {
            if let Ok(text) = std::str::from_utf8(answer) {
                if text.starts_with("error ") || text.starts_with("unavailable ") {
                    return split_answer_body(text, false).and_then(|_| Err(bad()));
                }
            }
        }
        return Err(bad());
    };
    let mut parts = ppm.splitn(5, |byte| *byte == b'\n');
    if parts.next() != Some(b"P6") {
        return Err(bad());
    }
    let stamp = parts
        .next()
        .and_then(|line| line.strip_prefix(b"# td-output-v1 "))
        .filter(|line| line.len() <= 80)
        .ok_or_else(bad)?;
    let stamp = std::str::from_utf8(stamp).map_err(|_| bad())?;
    if decode_output_stamp(stamp)?.output == 0 {
        return Err(bad());
    }
    let dimensions = parts
        .next()
        .filter(|line| line.len() <= 64)
        .ok_or_else(bad)?;
    let dimensions = std::str::from_utf8(dimensions).map_err(|_| bad())?;
    let (width, height) = dimensions.split_once(' ').ok_or_else(bad)?;
    let dimension = |word: &str| -> Result<usize, ControlFailure> {
        if word.is_empty() || !word.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(bad());
        }
        word.parse::<usize>()
            .ok()
            .filter(|n| (1..=crate::MAX_UI_DIMENSION).contains(n))
            .ok_or_else(bad)
    };
    let width = dimension(width)?;
    let height = dimension(height)?;
    if parts.next() != Some(b"255") {
        return Err(bad());
    }
    let pixels = width.checked_mul(height).ok_or_else(bad)?;
    if pixels
        .checked_mul(4)
        .is_none_or(|n| n > crate::MAX_UI_FRAME_BYTES)
    {
        return Err(bad());
    }
    let rgb = parts.next().ok_or_else(bad)?;
    if pixels.checked_mul(3) != Some(rgb.len()) {
        return Err(bad());
    }
    Ok(ppm)
}

fn parse_counter(word: &str) -> Option<u64> {
    if word.is_empty()
        || word.len() > 20
        || (word.len() > 1 && word.starts_with('0'))
        || !word.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    word.parse().ok()
}

fn decode_output_stamp(record: &str) -> Result<crate::headless::OutputStamp, ControlFailure> {
    let bad = || ControlFailure::Unreachable("malformed output identity".into());
    let (session, output) = record.split_once(" output=").ok_or_else(bad)?;
    let session = session.strip_prefix("session=").ok_or_else(bad)?;
    Ok(crate::headless::OutputStamp {
        session: parse_session(session).ok_or_else(bad)?,
        output: parse_counter(output).ok_or_else(bad)?,
    })
}

/// Read to the end, but KEEP what arrived before a failure.
///
/// The compositor answers an over-long request and then closes with the
/// caller's unread bytes still queued, which reaches the caller as
/// `ConnectionReset` — and discarding the answer on that error threw away the
/// very refusal the compositor wrote to spare the caller a guess. Its own
/// function because that rule is not reachable through `ask`: `ask` renders
/// the request itself, so no request it can send provokes the close.
fn read_answer(
    admission: &crate::allocation::Alloc,
    stream: &mut UnixStream,
    mut answer: Vec<u8>,
) -> Result<Vec<u8>, ControlFailure> {
    let mut chunk = [0u8; 512];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => match chunk.get(..count) {
                Some(read) => crate::allocation::extend_from_slice_in(admission, &mut answer, read)
                    .map_err(|_| ControlFailure::OutOfMemory)?,
                None => break,
            },
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => {
                if answer.is_empty() {
                    return Err(ControlFailure::Unreachable(format!(
                        "read control answer: {error}"
                    )));
                }
                break;
            }
        }
    }
    Ok(answer)
}

/// What the client makes of an answer. The compositor refusing a request is
/// not the same failure as never reaching one, and a caller that cannot tell
/// them apart cannot tell a typo from a session that is not running.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlFailure {
    OutOfMemory,
    Unreachable(String),
    Refused(String),
}

impl ControlFailure {
    pub fn message(&self) -> &str {
        match self {
            ControlFailure::Unreachable(message) | ControlFailure::Refused(message) => message,
            ControlFailure::OutOfMemory => "out of memory",
        }
    }

    /// Two statuses rather than one, for the reason above: 2 is "the
    /// compositor said no", 1 is "there was nobody to ask".
    pub fn exit_code(&self) -> i32 {
        match self {
            ControlFailure::Unreachable(_) | ControlFailure::OutOfMemory => 1,
            ControlFailure::Refused(_) => 2,
        }
    }
}

/// The `windows=` count the report's first line declares, if it declares one.
///
/// Read off the `output` line rather than counted from the records, because
/// the whole point is to have a number that came from the SENDER: a count
/// derived from what arrived would agree with what arrived no matter how much
/// of it was lost.
fn declared_windows(body: &str) -> Option<usize> {
    body.lines()
        .next()?
        .split_whitespace()
        .find_map(|field| field.strip_prefix("windows="))
        .and_then(|count| count.parse().ok())
}

/// Decode legacy layout/ordinary-order replies and shared error statuses.
///
/// The terminator is REQUIRED. `splitn` would hand back the whole answer as a
/// status when there is no newline in it, so a truncated `ok` — a compositor
/// killed mid-write, or something else entirely on the path — would exit 0 as
/// a success carrying no report. Nothing on this protocol writes a status
/// without a newline, so demanding one costs a caller nothing and turns a
/// half-answer into the failure it is.
///
/// `reported` is whether the REQUEST was one that owes a body, which only the
/// caller knows: an ordinary order's answer is `ok` and nothing else, and a
/// layout question's is a report. Input receipts use their own decoder.
/// Judged without it, the emptiest truncation of all — a `layout`
/// answer cut to its status line — was indistinguishable from a `fullscreen`
/// that worked, so the one case the count exists to catch slipped through the
/// gap left for orders.
fn split_answer_body(answer: &str, reported: bool) -> Result<&str, ControlFailure> {
    let Some((status, body)) = answer.split_once('\n') else {
        return Err(ControlFailure::Unreachable(format!(
            "control answer has no status line: '{answer}'"
        )));
    };
    if status == "ok" {
        // Every record the report writes ends in a newline, so a body that
        // does not is one the compositor gave up part way through — which
        // either the deadline or the socket's write timeout can cause. Same
        // argument as the status line's own terminator, one level down.
        if !body.is_empty() && !body.ends_with('\n') {
            return Err(ControlFailure::Unreachable(
                "control answer body is truncated".to_string(),
            ));
        }
        if !reported {
            // A legacy order's answer is the status line alone, so a body
            // here is an answer this client does not understand — and reading
            // one as success is how a caller comes to trust a compositor that
            // is saying something else entirely.
            if !body.is_empty() {
                return Err(ControlFailure::Unreachable(
                    "control answer carries a body an order does not".to_string(),
                ));
            }
            return Ok("");
        }
        // A report owes all four of its record kinds. The bar's line is
        // derived from the same arrangement the windows are, so a report
        // without it is not a shorter report but a broken one; the open-with
        // card's line follows it on every report, up or not, so one cut
        // before it is not read as a report with no card. They are the two
        // records the count is structurally unable to notice missing.
        //
        // Only these are checked by shape. That the OUTPUT line comes first
        // is already required by the count below, which is read from line one
        // and found nowhere else, so a second check for it could not fail.
        let mut lines = body.lines().skip(1);
        let bar = lines
            .next()
            .is_some_and(|line| line.starts_with("workspace "));
        let card = lines
            .next()
            .is_some_and(|line| line.starts_with("open-with "));
        if !bar || !card {
            return Err(ControlFailure::Unreachable(
                "control report carries no workspace or open-with line".to_string(),
            ));
        }
        // And the count, which is what catches the truncation the terminator
        // CANNOT see: a body abandoned cleanly between records is well formed
        // and merely short, so nothing about its shape says anything is
        // missing. Emitting `windows=` without reading it here would leave
        // that hole open while the design recorded it as closed.
        let Some(promised) = declared_windows(body) else {
            return Err(ControlFailure::Unreachable(
                "control answer body declares no window count".to_string(),
            ));
        };
        let carried = body
            .lines()
            .filter(|line| line.starts_with("window "))
            .count();
        if carried != promised {
            return Err(ControlFailure::Unreachable(format!(
                "control answer promised {promised} windows and carried {carried}"
            )));
        }
        return Ok(body);
    }
    if let Some(message) = status.strip_prefix("error ") {
        return Err(ControlFailure::Refused(message.to_string()));
    }
    // The compositor's own fault rather than the request's, so it is the
    // exit code that says "there is nothing to ask" and not the one that says
    // "you asked wrongly".
    if let Some(message) = status.strip_prefix("unavailable ") {
        return Err(ControlFailure::Unreachable(message.to_string()));
    }
    Err(ControlFailure::Unreachable(format!(
        "control answer is not a status line: '{status}'"
    )))
}

/// The help text, which is `USAGE` and nothing else — so a request the parser
/// takes and the help does not name is impossible to write.
pub fn help() -> String {
    let mut out = String::from("td-ctl [--socket PATH] <request>\n\n");
    // Measured rather than guessed: a fixed column that the longest form
    // outgrows puts that one description somewhere no other line's is, which
    // is exactly the entry a reader most needs to line up.
    let column = USAGE.iter().map(|(form, _)| form.len()).max().unwrap_or(0);
    for (form, what) in USAGE {
        out.push_str(&format!("  {form:<column$} {what}\n"));
    }
    // Where the socket comes from, said HERE, because a caller who has to
    // discover it by failing first has been told nothing by the failure that
    // the help could not have told it in advance. `--socket` comes first or
    // not at all: everything after the request's own words is the request.
    out.push_str(
        "\nThe socket is $TD_CONTROL_SOCKET unless --socket names one, and\n\
         --socket must come before the request.\n\
         Exit: 0 answered, 2 the request was refused, 1 no compositor answered.\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    pub(crate) fn answer(runtime: &Mutex<Runtime>, line: &str) -> String {
        answer_with_input(runtime, line, None)
    }

    fn read_bounded_test(
        stream: &mut UnixStream,
        deadline: Instant,
        limit: usize,
    ) -> Result<Vec<u8>, ControlFailure> {
        read_bounded(
            &crate::allocation::Alloc::UNLIMITED,
            stream,
            deadline,
            limit,
            Vec::new(),
        )
    }

    impl Request {
        pub fn parse(line: &str) -> Result<Request, String> {
            static POLICY: crate::allocation::Alloc = crate::allocation::Alloc::UNLIMITED;
            Self::parse_in(&POLICY, line)
        }
        fn render(self) -> String {
            self.to_string()
        }
        fn grant_request(&self) -> Option<GrantRequest> {
            self.grant_request_in(&crate::allocation::Alloc::UNLIMITED)
                .unwrap()
        }
    }
    fn clean_title(title: Option<&str>) -> String {
        Title(title).to_string()
    }

    fn clean_app_id(id: Option<&str>) -> String {
        AppId(id).to_string()
    }

    fn answer_with_input(
        runtime: &Mutex<Runtime>,
        line: &str,
        seat: Option<&mut crate::input::AutomationSeat>,
    ) -> String {
        let mut answer = String::new();
        apply_parsed(runtime, Request::parse(line), seat, |part| {
            answer.push_str(part);
            Ok(())
        })
        .unwrap();
        answer
    }
    fn application_answer(
        runtime: &Mutex<Runtime>,
        authority: &crate::authority::Launcher,
        request: Request,
        deadline: Instant,
    ) -> String {
        let admission = Alloc::UNLIMITED;
        application_answer_in(&admission, runtime, authority, request, deadline)
            .unwrap()
            .into_owned()
    }
    fn cache_answer(name: &str, answer: CacheAnswer) -> String {
        let admission = Alloc::UNLIMITED;
        cache_answer_in(&admission, name, answer)
            .unwrap()
            .into_owned()
    }
    fn grant_answer(answer: GrantAnswer) -> String {
        let admission = Alloc::UNLIMITED;
        grant_answer_in(&admission, answer).unwrap().into_owned()
    }
    fn ask(path: &Path, request: Request) -> Result<String, ControlFailure> {
        static POLICY: crate::allocation::Alloc = crate::allocation::Alloc::UNLIMITED;
        ask_in(&POLICY, path, request)
    }
    fn decode_grant_answer(
        answer: &[u8],
        kind: GrantKind,
        verb: GrantVerb,
    ) -> Result<String, ControlFailure> {
        static POLICY: crate::allocation::Alloc = crate::allocation::Alloc::UNLIMITED;
        decode_grant_answer_in(&POLICY, answer.to_vec(), kind, verb)
    }
    fn read_capture(stream: &mut UnixStream, deadline: Instant) -> Result<Vec<u8>, ControlFailure> {
        read_bounded(
            &crate::allocation::Alloc::UNLIMITED,
            stream,
            deadline,
            MAX_CAPTURE_BYTES,
            Vec::new(),
        )
    }

    fn split_answer(answer: &str, reported: bool) -> Result<String, ControlFailure> {
        split_answer_body(answer, reported).map(str::to_string)
    }

    /// The stock listener's loop without the authority or the headless
    /// grants.
    fn accept(
        connections: impl Iterator<Item = io::Result<UnixStream>>,
        runtime: &Mutex<Runtime>,
        policy: SocketPolicy,
    ) {
        accept_with_input(connections, runtime, policy, None, false, None);
    }
    use std::collections::BTreeSet;

    fn input_line(line: &str, session: u128) -> String {
        let (verb, rest) = line.split_once(' ').unwrap_or((line, ""));
        format!("{verb} {session:032x} {rest}")
    }

    #[test]
    fn clipboard_control_grammar_and_reply_identity_are_strict() {
        let arm = Request::ClipboardArm {
            session: 7,
            window: 12,
        };
        let reply = format!(
            "ok\ntd-clipboard-v1 session={:032x} hold=1 window=@12 state=armed\n",
            7,
        );
        assert_eq!(Request::parse(&arm.render()).unwrap(), arm);
        assert_eq!(
            decode_clipboard_record(reply.as_bytes(), arm).unwrap(),
            &reply[3..]
        );
        for end in 0..reply.len() {
            assert!(decode_clipboard_record(&reply.as_bytes()[..end], arm).is_err());
        }
        for (from, to) in [
            ("hold=1", "hold=0"),
            ("hold=1", "hold=01"),
            ("hold=1", "hold=18446744073709551616"),
            ("hold=1", "hold=+1"),
            ("window=@12", "window=@012"),
            ("window=@12", "window=@13"),
            ("state=armed", "state=held"),
            ("state=armed", "state=unknown"),
            (" state=", "  state="),
            ("\n", "\r\n"),
            ("state=armed\n", "state=armed\n\n"),
            (
                "session=00000000000000000000000000000007",
                "session=00000000000000000000000000000008",
            ),
        ] {
            assert!(decode_clipboard_record(reply.replace(from, to).as_bytes(), arm).is_err());
        }
        assert!(decode_clipboard_record(&[b'x'; REQUEST_LIMIT + 1], arm).is_err());
        assert!(decode_clipboard_record(b"ok\n", arm).is_err());
        assert_eq!(
            decode_clipboard_record(b"unavailable disabled\n", arm),
            Err(ControlFailure::Unreachable("disabled".into()))
        );
        for action in [
            ClipboardAction::Status,
            ClipboardAction::Release,
            ClipboardAction::Drop,
        ] {
            let request = Request::Clipboard {
                session: 7,
                hold: 1,
                action,
            };
            assert_eq!(Request::parse(&request.render()).unwrap(), request);
            for state in [
                "armed",
                "held",
                "released",
                "dropped",
                "expired",
                "invalidated",
                "failed",
            ] {
                let reply = reply.replace("state=armed", &format!("state={state}"));
                let valid = action == ClipboardAction::Status
                    || (action == ClipboardAction::Release && state == "released")
                    || (action == ClipboardAction::Drop && state == "dropped");
                assert_eq!(
                    decode_clipboard_record(reply.as_bytes(), request).is_ok(),
                    valid
                );
                assert!(decode_clipboard_record(
                    reply.replace("hold=1", "hold=2").as_bytes(),
                    request
                )
                .is_err());
            }
            for id in ["0", "01", "+1", "-1", "18446744073709551616", "1 extra"] {
                assert!(Request::parse(&format!("{} {:032x} {id}", action.verb(), 7)).is_err());
            }
        }
        for line in [
            "clipboard-arm",
            "clipboard-arm 7 @12",
            "clipboard-arm 00000000000000000000000000000007 @0",
            "clipboard-arm 00000000000000000000000000000007 @12 extra",
            "clipboard-status",
            "clipboard-release",
            "clipboard-drop",
        ] {
            assert!(Request::parse(line).is_err());
        }
    }

    #[test]
    fn client_observation_grammar_is_exact_bounded_and_generation_guarded() {
        let reply = format!(
            "ok\ntd-client-v1 session={:032x} window=@12 client=5 commit=8 output=9 current=yes\n",
            7,
        );
        assert_eq!(
            decode_client_observation(reply.as_bytes(), 7, 12).unwrap(),
            &reply[3..]
        );
        for end in 0..reply.len() {
            assert!(decode_client_observation(&reply.as_bytes()[..end], 7, 12).is_err());
        }
        assert!(decode_client_observation(reply.as_bytes(), 8, 12).is_err());
        assert!(decode_client_observation(reply.as_bytes(), 7, 13).is_err());
        for (from, to) in [
            ("current=yes", "current=no"),
            ("commit=8", "commit=18446744073709551615"),
            ("output=9", "output=18446744073709551615"),
        ] {
            assert!(decode_client_observation(reply.replace(from, to).as_bytes(), 7, 12).is_ok());
        }
        for (from, to) in [
            ("session=00000000000000000000000000000007", "session=7"),
            ("window=@12", "window=@012"),
            ("client=5", "client=0"),
            ("client=5", "client=05"),
            ("commit=8", "commit=0"),
            ("commit=8", "commit=+1"),
            ("commit=8", "commit=01"),
            ("commit=8", "commit=18446744073709551616"),
            ("output=9", "output=0"),
            ("current=yes", "current=true"),
            ("current=yes\n", "current=yes\n\n"),
            ("current=yes\n", "current=yes extra\n"),
            (" client=", "  client="),
            ("client=5", "other=5"),
        ] {
            let invalid = reply.replace(from, to);
            assert!(
                decode_client_observation(invalid.as_bytes(), 7, 12).is_err(),
                "{invalid}"
            );
        }
        let zero = reply
            .replace("commit=8", "commit=0")
            .replace("output=9", "output=0")
            .replace("current=yes", "current=no");
        assert!(decode_client_observation(zero.as_bytes(), 7, 12).is_ok());
        assert!(decode_client_observation(&[b'x'; REQUEST_LIMIT + 1], 7, 12).is_err());
        assert_eq!(
            decode_client_observation(b"error capture automation is disabled\n", 7, 12),
            Err(ControlFailure::Refused(
                "capture automation is disabled".into()
            ))
        );
        assert_eq!(
            decode_client_observation(b"unavailable client observation window is gone\n", 7, 12),
            Err(ControlFailure::Unreachable(
                "client observation window is gone".into()
            ))
        );
        let request = Request::ObserveClient {
            session: 7,
            window: 12,
        };
        assert_eq!(Request::parse(&request.render()).unwrap(), request);
        for line in [
            "observe-client",
            "observe-client 7 @12",
            "observe-client 00000000000000000000000000000007 @0",
            "observe-client 00000000000000000000000000000007 @12 extra",
        ] {
            assert!(Request::parse(line).is_err());
        }
    }

    #[test]
    fn input_receipts_bind_the_session_and_exact_positive_counter() {
        let reply = b"ok\ntd-action-v1 session=00000000000000000000000000000007 action=1\n";
        assert_eq!(
            decode_input_receipt(reply, 7).unwrap(),
            std::str::from_utf8(&reply[3..]).unwrap()
        );
        for end in 0..reply.len() {
            assert!(decode_input_receipt(&reply[..end], 7).is_err());
        }
        assert_eq!(
            decode_input_receipt(reply, 8),
            Err(ControlFailure::Unreachable(
                "input receipt belongs to another session".into()
            ))
        );
        for action in [
            "0",
            "00",
            "01",
            "+1",
            "-1",
            "18446744073709551616",
            "1\n",
            "1 extra",
        ] {
            let reply = format!("ok\ntd-action-v1 session={:032x} action={action}\n", 7);
            assert!(
                decode_input_receipt(reply.as_bytes(), 7).is_err(),
                "{action}"
            );
        }
        let maximum = format!("ok\ntd-action-v1 session={:032x} action={}\n", 7, u64::MAX);
        assert!(decode_input_receipt(maximum.as_bytes(), 7).is_ok());
        assert!(decode_input_receipt(b"ok\n", 7).is_err());
        assert!(decode_input_receipt(&[b'x'; REQUEST_LIMIT + 1], 7).is_err());
        assert_eq!(
            decode_input_receipt(b"error input session identity does not match\n", 7),
            Err(ControlFailure::Refused(
                "input session identity does not match".into()
            ))
        );
        assert_eq!(
            decode_input_receipt(b"unavailable input delivery failed\n", 7),
            Err(ControlFailure::Unreachable("input delivery failed".into()))
        );
        for session in [
            "",
            "7",
            "0000000000000000000000000000000F",
            "0000000000000000000000000000000g",
        ] {
            assert!(Request::parse(&format!("key {session} 0 30 down")).is_err());
            let reply = format!("ok\ntd-action-v1 session={session} action=1\n");
            assert_eq!(
                decode_input_receipt(reply.as_bytes(), 7),
                Err(ControlFailure::Unreachable(
                    "malformed input receipt".into()
                ))
            );
        }
    }

    #[test]
    fn stale_input_sessions_preserve_depressed_state_and_receipt_numbering() {
        let (runtime, _frame) = session(SurfaceKey {
            client: 7,
            object: 7,
        });
        let mut seat = crate::input::AutomationSeat::default();
        let receipt = |action| format!("ok\ntd-action-v1 session={:032x} action={action}\n", 7);
        assert_eq!(
            answer_with_input(&runtime, &input_line("key 0 42 down", 7), Some(&mut seat)),
            receipt(1)
        );
        let before = runtime.lock().unwrap().keyboard_snapshot();
        let pointer = runtime.lock().unwrap().pointer_snapshot();
        for line in [
            "key 1 42 up",
            "release-keys 2",
            "pointer 3 0 0 1 0 0",
            "release-input 4",
        ] {
            assert_eq!(
                answer_with_input(&runtime, &input_line(line, 8), Some(&mut seat)),
                "error input session identity does not match\n"
            );
        }
        assert_eq!(runtime.lock().unwrap().keyboard_snapshot(), before);
        assert_eq!(runtime.lock().unwrap().pointer_snapshot(), pointer);
        // An accepted duplicate is still a completed request, not deduplication.
        assert_eq!(
            answer_with_input(&runtime, &input_line("key 5 42 down", 7), Some(&mut seat)),
            receipt(2)
        );
        assert_eq!(runtime.lock().unwrap().keyboard_snapshot(), before);
        assert_eq!(
            answer_with_input(&runtime, &input_line("release-input 6", 7), Some(&mut seat)),
            receipt(3)
        );
        assert!(runtime.lock().unwrap().keyboard_snapshot().keys.is_empty());
    }

    #[test]
    fn gpu_stats_require_an_unlocked_live_output_and_a_complete_report() {
        fn decode_gpu_stats(answer: &[u8]) -> Result<&str, ControlFailure> {
            let admission = crate::allocation::Alloc::UNLIMITED;
            decode_gpu_stats_in(&admission, answer)
        }
        assert_eq!(
            decode_gpu_stats_in(&crate::allocation::Alloc::new(0), b"ok\nbad\n"),
            Err(ControlFailure::OutOfMemory)
        );
        assert!(Request::parse("gpu-stats reset").is_err());
        let (chain, _) = crate::drm::testing::live_chain();
        let mut runtime = Runtime::new(chain);
        runtime.record_copy_time(Duration::from_micros(20), Duration::from_micros(42), true);
        for _ in 0..2 {
            let Answer::Report(report) = apply(&mut runtime, Request::GpuStats).unwrap() else {
                panic!("missing stats");
            };
            assert!(report.contains("helper_gpu=1\nhelper_jobs=1\nhelper_us=20\nlock_us=42\n"));
            let wire = format!("ok\n{report}");
            assert_eq!(decode_gpu_stats(wire.as_bytes()).unwrap(), report);
            assert!(decode_gpu_stats(wire.trim_end().as_bytes()).is_err());
            for bad in [
                "disabled=2",
                "disabled=-1",
                "disabled=00",
                "gpu_flips=0",
                "",
            ] {
                assert!(decode_gpu_stats(wire.replace("disabled=0", bad).as_bytes()).is_err());
            }
            assert!(decode_gpu_stats(format!("{wire}extra=0\n").as_bytes()).is_err());
        }
        let max = crate::gpu::Stats::default()
            .fields()
            .map(|(name, _)| name.len() + 22)
            .sum::<usize>();
        assert!(max + 3 < REQUEST_LIMIT);
        runtime.admission = crate::allocation::Alloc::new(0);
        assert!(matches!(apply(&mut runtime, Request::GpuStats), Err(reason) if reason.is_empty()));
        runtime.admission = crate::allocation::Alloc::UNLIMITED;
        runtime.enable_attention(true);
        runtime.lock_session(&crate::input::test_origin()).unwrap();
        assert!(
            matches!(apply(&mut runtime, Request::GpuStats), Err(reason) if reason == "GPU statistics unavailable")
        );
        runtime.admission = crate::allocation::Alloc::new(0);
        assert!(matches!(apply(&mut runtime, Request::GpuStats), Err(reason) if reason.is_empty()));
    }

    #[test]
    fn gpu_selftest_accepts_no_operands_and_consumes_one_card_only_while_unlocked() {
        assert!(Request::parse("gpu-selftest /dev/dri/card0").is_err());
        let dir = crate::temp_dir::TempDir::new("td-ctl-gpu").unwrap();
        let path = dir.join("fb");
        let fb = crate::framebuffer::Framebuffer::test_file(&path, 240, 600, 240 * 4).unwrap();
        let mut runtime = Runtime::new(fb);
        assert!(apply(&mut runtime, Request::GpuStats).is_err());
        assert!(matches!(
            apply(&mut runtime, Request::GpuSelftest),
            Ok(Answer::GpuUnavailable)
        ));
        let standin = Arc::new(std::fs::File::open(&path).unwrap());
        runtime.diagnostic_card = Some(crate::drm::Diagnostic::standin(Arc::clone(&standin)));
        assert!(Arc::ptr_eq(
            &take_diagnostic_card(&mut runtime).unwrap().card,
            &standin
        ));
        assert!(take_diagnostic_card(&mut runtime).is_none());
        runtime.diagnostic_card = Some(crate::drm::Diagnostic::standin(standin));
        runtime.enable_attention(true);
        runtime.lock_session(&crate::input::test_origin()).unwrap();
        assert!(take_diagnostic_card(&mut runtime).is_none());
        assert!(runtime.diagnostic_card.is_some());
    }

    #[test]
    fn every_request_survives_the_round_trip_its_own_spelling_makes() {
        // `render` is what the client writes and `parse` is what the server
        // reads, so a variant they disagree about is one the binary cannot
        // send. Every variant, since the pair is written by hand.
        let every = [
            Request::Layout,
            Request::LockState,
            Request::ResumeState,
            Request::JobFailed(JobName::parse("mail-backup").unwrap()),
            Request::JobClear(JobName::parse("mail-backup").unwrap()),
            Request::Dmabuf,
            Request::GpuSelftest,
            Request::GpuStats,
            Request::Workspace(1),
            Request::Workspace(9),
            Request::Send(4),
            Request::Focus(Direction::Left),
            Request::Focus(Direction::Right),
            Request::Focus(Direction::Up),
            Request::Focus(Direction::Down),
            Request::Move(Direction::Left),
            Request::Move(Direction::Down),
            Request::Fullscreen,
            Request::Present(Presentation::Split),
            Request::Present(Presentation::Stacked),
            Request::Present(Presentation::Tabbed),
            Request::Group,
            Request::FocusWindow(12),
            Request::SendWindow(12, 7),
            Request::MoveWindow(40, Direction::Right),
            Request::Key {
                session: 0,
                time: 0,
                code: 1,
                pressed: true,
            },
            Request::Key {
                session: u128::MAX,
                time: u32::MAX,
                code: 247,
                pressed: false,
            },
            Request::ReleaseKeys {
                session: 7,
                time: u32::MAX,
            },
            Request::ReleaseInput {
                session: 7,
                time: u32::MAX,
            },
            Request::Capture,
            Request::Observe,
            Request::Pointer {
                session: 7,
                report: crate::input::AutomationPointer {
                    time: u32::MAX,
                    x: 16383,
                    y: 0,
                    buttons: 255,
                    vertical: -120,
                    horizontal: 120,
                },
            },
        ];
        let name = ApplicationName::parse(Some("delete-data.v2_x"), "status").unwrap();
        let every = every.into_iter().chain(
            [
                CacheVerb::Status,
                CacheVerb::Install,
                CacheVerb::Update,
                CacheVerb::Remove,
                CacheVerb::DeleteData,
            ]
            .map(|verb| Request::Application { verb, name })
            .into_iter()
            .chain([
                Request::Launch(name),
                Request::Grants {
                    kind: GrantKind::Application,
                    name,
                },
                Request::Grants {
                    kind: GrantKind::Sandbox,
                    name,
                },
                Request::Network {
                    name,
                    network: GrantNetwork::Off,
                },
                Request::Network {
                    name,
                    network: GrantNetwork::Host,
                },
            ]),
        );
        let paths = [
            "Pictures",
            "My Pictures",
            " leading space",
            "a/b/c",
            "Téléchargements",
        ]
        .map(|path| GrantPath::parse(path).unwrap());
        let kinds = [GrantKind::Application, GrantKind::Sandbox];
        let every = every.chain(paths.iter().flat_map(|path| {
            kinds.into_iter().flat_map(|kind| {
                [
                    Request::Grant {
                        kind,
                        name,
                        access: GrantAccess::ReadOnly,
                        path: *path,
                    },
                    Request::Grant {
                        kind,
                        name,
                        access: GrantAccess::ReadWrite,
                        path: *path,
                    },
                    Request::Revoke {
                        kind,
                        name,
                        path: *path,
                    },
                ]
            })
        }));
        for request in every {
            let line = request.render();
            assert_eq!(
                Request::parse(&line),
                Ok(request),
                "'{line}' did not parse back to what wrote it"
            );
        }
    }

    /// One word of a USAGE form as a caller would actually type it. A literal
    /// stands for itself; `<a|b>` takes its first alternative, since the
    /// grammar has to accept all of them; other placeholders name a range,
    /// timestamp or id, whose spelling is the thing
    /// this is checking.
    fn example(word: &str) -> String {
        let Some(inner) = word.strip_prefix('<').and_then(|w| w.strip_suffix('>')) else {
            return word.to_string();
        };
        match inner {
            "session" => format!("{:032x}", 7),
            "1-9" => "1".to_string(),
            "hold" => "1".to_string(),
            "time-ms" => "0".to_string(),
            "1-247" => "30".to_string(),
            "x" | "y" | "buttons" | "vertical" | "horizontal" => "0".to_string(),
            "@id" => "@12".to_string(),
            "application" => "firefox".to_string(),
            alternation => alternation
                .split('|')
                .next()
                .unwrap_or(alternation)
                .to_string(),
        }
    }

    #[test]
    fn keyboard_requests_refuse_malformed_or_out_of_range_fields() {
        for line in [
            "key",
            "key 0",
            "key 0 30",
            "key 0 0 down",
            "key 0 248 down",
            "key 0 65536 down",
            "key -1 30 down",
            "key +1 30 down",
            "key 4294967296 30 down",
            "key 0 +30 down",
            "key 0 -30 down",
            "key 0 30 repeat",
            "key 0 30 down extra",
            "release-keys",
            "release-keys -1",
            "release-keys 4294967296",
            "release-keys 0 extra",
        ] {
            assert!(Request::parse(line).is_err(), "legacy input: {line}");
            assert!(Request::parse(&input_line(line, 7)).is_err(), "{line}");
        }
    }

    #[test]
    fn trusted_runtime_miswiring_has_a_framed_unavailable_reply() {
        let (runtime, _frame) = session(SurfaceKey {
            client: 7,
            object: 7,
        });
        runtime.lock().unwrap().enable_attention(true);
        let before = runtime.lock().unwrap().keyboard_snapshot();
        let mut keys = crate::input::AutomationSeat::default();
        for line in [
            "key 0 30 down",
            "release-keys 1",
            "pointer 2 0 0 0 0 0",
            "pointer 2 16383 16383 1 0 0",
            "release-input 3",
        ] {
            assert_eq!(
                answer_with_input(&runtime, &input_line(line, 7), Some(&mut keys)),
                "unavailable input automation refuses a trusted-attention runtime\n"
            );
        }
        assert_eq!(runtime.lock().unwrap().keyboard_snapshot(), before);
    }

    #[test]
    fn pointer_wire_fields_and_runtime_coordinates_are_bounded() {
        for line in [
            "pointer",
            "pointer 0 1 2 3 4",
            "pointer 0 -1 2 0 0 0",
            "pointer 0 1 +2 0 0 0",
            "pointer 0 16384 0 0 0 0",
            "pointer 0 0 0 256 0 0",
            "pointer 0 0 0 0 -121 0",
            "pointer 0 0 0 0 0 121",
            "pointer 0 0 0 0 --1 0",
            "pointer 0 0 0 0 +1 0",
            "pointer 0 0 0 0 0 0 extra",
            "release-input",
            "release-input -1",
            "release-input 0 extra",
        ] {
            assert!(Request::parse(line).is_err(), "legacy input: {line}");
            assert!(Request::parse(&input_line(line, 7)).is_err(), "{line}");
        }
        let (runtime, _frame) = session(SurfaceKey {
            client: 7,
            object: 7,
        });
        let width = runtime.lock().unwrap().width();
        let before = runtime.lock().unwrap().pointer_snapshot();
        let mut seat = crate::input::AutomationSeat::default();
        let line = input_line(&format!("pointer 0 {width} 0 1 0 0"), 7);
        assert_eq!(
            answer_with_input(&runtime, &line, Some(&mut seat)),
            "error pointer coordinates outside the output\n"
        );
        assert_eq!(runtime.lock().unwrap().pointer_snapshot(), before);
        for line in ["pointer 0 0 0 1 0 0", "release-input 1"] {
            assert_eq!(
                answer(&runtime, &input_line(line, 7)),
                "error input automation is disabled\n"
            );
        }
    }

    #[test]
    fn capture_decoder_requires_exact_bounded_binary_framing() {
        let valid = b"ok\nP6\n# td-output-v1 session=00000000000000000000000000000001 output=1\n1 1\n255\n\x00\xff\x0a";
        assert_eq!(decode_capture(valid).unwrap(), &valid[3..]);
        for end in 0..valid.len() {
            assert!(decode_capture(&valid[..end]).is_err(), "prefix {end}");
        }
        let mut extra = valid.to_vec();
        extra.push(0);
        assert!(decode_capture(&extra).is_err());
        for reply in [
            "ok\nP3\n1 1\n255\nabc",
            "ok\nP6\n0 1\n255\n",
            "ok\nP6\n16385 1\n255\n",
            "ok\nP6\n4096 2160\n255\n",
            "ok\nP6\n1 1 1\n255\nabc",
            "ok\nP6\n+1 1\n255\nabc",
            "ok\nP6\n1 1\n256\nabc",
            "ok\nP6\n18446744073709551616 1\n255\n",
            "ok\nP6\n1 1\r\n255\nabc",
            "ok\nP6\n1\t1\n255\nabc",
            "ok\nP6\n1  1\n255\nabc",
            "ok\nP6\n1 1 \n255\nabc",
        ] {
            let stamped = reply.replacen(
                "P6\n",
                "P6\n# td-output-v1 session=00000000000000000000000000000001 output=1\n",
                1,
            );
            assert!(decode_capture(stamped.as_bytes()).is_err(), "{reply}");
        }
        assert!(decode_capture(b"ok\nP6\n1 1\n255\nabc").is_err());
        assert_eq!(
            decode_capture(b"error capture automation is disabled\n"),
            Err(ControlFailure::Refused(
                "capture automation is disabled".into()
            ))
        );
        assert_eq!(
            decode_capture(b"unavailable output failed\n"),
            Err(ControlFailure::Unreachable("output failed".into()))
        );
        assert!(Request::parse("capture extra").is_err());
    }

    #[test]
    fn capture_reader_bounds_stalled_and_oversized_replies() {
        let (mut reader, _writer) = UnixStream::pair().unwrap();
        assert!(read_capture(&mut reader, Instant::now() + Duration::from_millis(20)).is_err());
        // Its size alone ends this one, however slowly a busy machine
        // passes 96 MiB on.
        let long = Duration::from_secs(120);
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            writer.set_write_timeout(Some(long)).unwrap();
            let _ = writer.write_all(&vec![0u8; MAX_CAPTURE_BYTES + 1]);
        });
        assert_eq!(
            read_capture(&mut reader, Instant::now() + long),
            Err(ControlFailure::Unreachable(
                "control reply exceeds byte limit".into()
            ))
        );
        drop(reader);
        worker.join().unwrap();
    }

    #[test]
    fn control_blocking_read_uses_only_the_remaining_conversation_budget() {
        let budget = Duration::from_millis(20);
        let (mut client, mut server) = UnixStream::pair().unwrap();
        server
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        client.write_all(b"capt").unwrap();
        assert!(read_request(
            &mut server,
            Instant::now() + budget,
            &mut [0; GRANT_REQUEST_LIMIT + 1]
        )
        .is_err());
        assert!(server.read_timeout().unwrap().unwrap() <= budget);
    }

    #[test]
    fn observation_reader_keeps_its_smaller_limit_and_deadline() {
        let (mut reader, _writer) = UnixStream::pair().unwrap();
        assert!(read_bounded_test(
            &mut reader,
            Instant::now() + Duration::from_millis(20),
            REQUEST_LIMIT
        )
        .is_err());
        for count in [REQUEST_LIMIT, REQUEST_LIMIT + 1] {
            let (mut reader, mut writer) = UnixStream::pair().unwrap();
            writer
                .set_write_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            writer.write_all(&vec![b'x'; count]).unwrap();
            drop(writer);
            let answer = read_bounded_test(
                &mut reader,
                Instant::now() + Duration::from_secs(1),
                REQUEST_LIMIT,
            );
            if count == REQUEST_LIMIT {
                assert_eq!(answer.unwrap().len(), count);
            } else {
                assert_eq!(
                    answer,
                    Err(ControlFailure::Unreachable(
                        "control reply exceeds byte limit".into()
                    ))
                );
            }
        }
    }

    #[test]
    fn control_blocking_write_uses_only_the_remaining_conversation_budget() {
        let budget = Duration::from_millis(20);
        let (_client, mut server) = UnixStream::pair().unwrap();
        server
            .set_write_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let pixels = vec![0u8; MAX_CAPTURE_BYTES];
        assert!(write_answer(&mut server, &pixels, Instant::now() + budget).is_err());
        assert!(server.write_timeout().unwrap().unwrap() <= budget);
    }

    #[test]
    fn capture_runtime_takes_a_fresh_paint_and_refuses_trusted_mode() {
        let frame = temporary("capture-fb");
        let framebuffer =
            crate::framebuffer::Framebuffer::test_file(&frame.0, 240, 600, 960).unwrap();
        let runtime = Mutex::new(Runtime::headless(framebuffer, 7));
        assert_eq!(
            answer(&runtime, "capture"),
            "error capture automation is disabled\n"
        );
        let mut runtime = runtime.lock().unwrap();
        let ppm = runtime.capture_public_ppm().unwrap();
        assert!(ppm.starts_with(b"P6\n"));
        runtime.defer_repaint();
        runtime.fail_next_repaint();
        assert!(
            runtime.capture_public_ppm().is_err(),
            "capture returned stale output"
        );
        let later = runtime.capture_public_ppm().unwrap();
        assert_ne!(later, ppm, "a later capture reused the output identity");
        assert_eq!(
            later.splitn(5, |b| *b == b'\n').last().unwrap(),
            ppm.splitn(5, |b| *b == b'\n').last().unwrap()
        );
        runtime.enable_attention(true);
        assert!(runtime.capture_public_ppm().is_err());
        assert!(runtime.observe_output().is_err());
    }

    #[test]
    fn output_identities_and_observations_have_exact_bounded_grammar() {
        let session = "0123456789abcdef0123456789abcdef";
        let record = format!("session={session} output=18446744073709551615");
        assert_eq!(decode_output_stamp(&record).unwrap().output, u64::MAX);
        assert!(decode_observation(&format!("{record} current=yes\n")).is_ok());
        assert!(decode_observation(&format!("session={session} output=0 current=no\n")).is_ok());
        for value in ["", "+1", "-1", "01", "00", "1 ", "18446744073709551616"] {
            assert!(decode_output_stamp(&format!("session={session} output={value}")).is_err());
        }
        for value in [
            "",
            "1",
            "0123456789abcdef0123456789abcdeF00",
            "g123456789abcdef0123456789abcdef",
        ] {
            assert!(decode_output_stamp(&format!("session={value} output=1")).is_err());
        }
        for ending in ["yes", "yes\r\n", "yes\n\n", "yes extra\n", "1\n"] {
            assert!(decode_observation(&format!("{record} current={ending}")).is_err());
        }
        assert!(decode_observation(&format!("session={session} output=0 current=yes\n")).is_err());
        for output in ["0", "+1", "18446744073709551616"] {
            let reply =
                format!("ok\nP6\n# td-output-v1 session={session} output={output}\n1 1\n255\nabc");
            assert!(decode_capture(reply.as_bytes()).is_err());
        }
        assert!(Request::parse("observe extra").is_err());
    }

    #[test]
    fn the_usage_placeholders_are_spelled_the_way_the_parser_reads_them() {
        // `example` is what the check below leans on, so its own reading of a
        // form is pinned rather than assumed: an alternation that silently
        // produced the whole `<a|b>` word would make every form fail, and one
        // that produced an empty string would make several pass for nothing.
        assert_eq!(example("focus"), "focus");
        assert_eq!(example("<1-9>"), "1");
        assert_eq!(example("<@id>"), "@12");
        assert_eq!(example("<left|right|up|down>"), "left");
        assert!(
            Request::parse("focus @12").is_ok(),
            "the id example is not one"
        );
    }

    #[test]
    fn the_help_text_names_every_verb_the_parser_takes() {
        // The two lists are one list, and this is what says so: a verb added
        // to the parser and not to `USAGE` is a request nobody can discover.
        let help = help();
        for verb in [
            "layout",
            "workspace",
            "send",
            "focus",
            "move",
            "fullscreen",
            "present",
            "group",
            "grants",
            "grant",
            "revoke",
            "network",
        ] {
            assert!(help.contains(verb), "help text does not name '{verb}'");
        }
        // And the other way: every USAGE entry parses AS WRITTEN, with each
        // placeholder filled in by its own spelling. Built from the verb
        // instead, this checked `send 1`, `focus left` and `move left` for all
        // eight entries, so the three addressed forms were never parsed at all
        // and USAGE could document an id syntax the parser refuses.
        for (form, _) in USAGE {
            let line: Vec<String> = form.split_whitespace().map(example).collect();
            let line = line.join(" ");
            assert!(
                Request::parse(&line).is_ok(),
                "help names '{form}' but '{line}' does not parse"
            );
        }
        // Every FORM, not every verb. Checked by verb, deleting all three
        // addressed entries left this green: `focus`, `send` and `move` were
        // still named by their unaddressed entries, so the half of the
        // vocabulary a caller cannot guess could go undocumented without a
        // test noticing. An addressed form is the half that needs the help
        // most — nothing about a window suggests it is spelled `@12`.
        for verb in ["send", "focus", "move"] {
            assert!(
                USAGE
                    .iter()
                    .any(|(form, _)| { form.starts_with(verb) && form.contains("<@id>") }),
                "the help text does not document the addressed '{verb}'"
            );
        }
    }

    #[test]
    fn a_request_that_is_not_one_is_refused_by_name() {
        for (line, expected) in [
            ("", "empty request"),
            ("   ", "empty request"),
            ("dance", "no such request 'dance'"),
            ("workspace", "'workspace' needs a workspace number"),
            ("workspace x", "'x' is not a workspace number"),
            ("workspace 0", "workspace 0 is outside 1-9"),
            ("workspace 10", "workspace 10 is outside 1-9"),
            ("send 0", "workspace 0 is outside 1-9"),
            ("focus", "'focus' needs a direction"),
            ("focus sideways", "'sideways' is not a direction"),
            ("present", "'present' needs a presentation"),
            ("present flat", "'flat' is not a presentation"),
            // An argument to a verb that takes none is a caller asking for
            // something else, and answering `ok` would be answering a request
            // nobody made.
            ("layout now", "'layout' takes no argument 'now'"),
            ("fullscreen 1", "'fullscreen' takes no argument '1'"),
            ("workspace 1 2", "'workspace' takes no argument '2'"),
        ] {
            let error = Request::parse(line).expect_err("'{line}' was accepted");
            assert!(
                error.contains(expected),
                "'{line}' was refused as '{error}', which does not name '{expected}'"
            );
        }
        // 256 is not a u8 and 1e0 is not an integer; both are refused as what
        // they are rather than wrapping into a workspace that exists.
        assert!(Request::parse("workspace 256").is_err());
        assert!(Request::parse("workspace 1e0").is_err());
    }

    #[test]
    fn a_clients_title_cannot_write_a_record_of_its_own() {
        // The one field a client chooses. A newline in it would end the line
        // and leave the rest looking like a record the compositor wrote — the
        // report's only injection, and this is the answer to it.
        let snapshot = ControlSnapshot {
            width: 100,
            height: 50,
            cursor: Default::default(),
            active_workspace: 1,
            occupied: vec![1],
            windows: vec![ControlWindow {
                handle: 9,
                key: SurfaceKey {
                    client: 7,
                    object: 3,
                },
                workspace: 1,
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 50,
                },
                visible: true,
                focused: true,
                fullscreen: false,
                floating: false,
                parent: None,
                app_id: None,
                title: Some("evil\nwindow id=9:9 workspace=2".to_string()),
            }],
            open_with: None,
        };
        let report = report(&snapshot);
        assert_eq!(
            report.lines().count(),
            4,
            "the title wrote a line of its own:\n{report}"
        );
        // The text itself survives, and must: a title is allowed to SAY
        // anything. What it may not do is become a record, and one `window`
        // line for one window is what says it did not.
        assert_eq!(
            report
                .lines()
                .filter(|line| line.starts_with("window "))
                .count(),
            1,
            "the forged record became a line of its own:\n{report}"
        );
        assert!(report.contains("title=evil window id=9:9 workspace=2"));
        // Every control character, not only the newline: a carriage return
        // repaints a line on a terminal, which hides what came before it.
        assert_eq!(clean_title(Some("a\r\t\u{7f}b")), "a   b");
        // A title of nothing but control characters is still a title that is
        // there, which is not the same answer as a client that set none.
        assert_eq!(clean_title(Some("\n")), " ");
        assert_eq!(clean_title(None), "");
        let long: String = std::iter::repeat_n('x', TITLE_LIMIT + 50).collect();
        assert_eq!(clean_title(Some(&long)).chars().count(), TITLE_LIMIT);
    }

    #[test]
    fn the_report_names_every_window_and_where_it_is() {
        let snapshot = ControlSnapshot {
            width: 800,
            height: 600,
            cursor: Default::default(),
            active_workspace: 2,
            occupied: vec![1, 2],
            windows: vec![
                ControlWindow {
                    handle: 11,
                    key: SurfaceKey {
                        client: 1,
                        object: 5,
                    },
                    workspace: 1,
                    rect: Rect {
                        x: 0,
                        y: 24,
                        width: 800,
                        height: 576,
                    },
                    visible: false,
                    focused: false,
                    fullscreen: false,
                    floating: false,
                    parent: None,
                    app_id: Some("org.td.term".to_string()),
                    title: Some("shell".to_string()),
                },
                ControlWindow {
                    handle: 12,
                    key: SurfaceKey {
                        client: 2,
                        object: 9,
                    },
                    workspace: 2,
                    rect: Rect {
                        x: 0,
                        y: 24,
                        width: 400,
                        height: 576,
                    },
                    visible: true,
                    focused: true,
                    fullscreen: false,
                    floating: false,
                    parent: None,
                    app_id: None,
                    title: None,
                },
            ],
            open_with: None,
        };
        assert_eq!(
            report(&snapshot),
            "output width=800 height=600 cursor_deadlines=0,0,0,0,0 \
             cursor_max_us=0 cursor_moves=0 cursor_late=0 windows=2\n\
             workspace active=2 occupied=1,2\n\
             open-with shown=no rows= settled=no\n\
             window id=@11 object=1:5 workspace=1 x=0 y=24 width=800 \
             height=576 visible=false focused=false fullscreen=false \
             floating=false parent= app_id=org.td.term title=shell\n\
             window id=@12 object=2:9 workspace=2 x=0 y=24 width=400 \
             height=576 visible=true focused=true fullscreen=false \
             floating=false parent= app_id= title=\n"
        );
    }

    /// An open-with card is one line, between the workspace and the windows:
    /// its rows in the card's order, comma-joined, and whether it takes a key.
    #[test]
    fn the_report_names_the_open_with_cards_rows() {
        let mut snapshot = ControlSnapshot {
            width: 800,
            height: 600,
            cursor: Default::default(),
            active_workspace: 1,
            occupied: vec![1],
            windows: Vec::new(),
            open_with: Some(OpenWithReport {
                rows: crate::open_with::handlers("firefox pdf"),
                settled: false,
            }),
        };
        assert_eq!(
            report(&snapshot),
            "output width=800 height=600 cursor_deadlines=0,0,0,0,0 \
             cursor_max_us=0 cursor_moves=0 cursor_late=0 windows=0\n\
             workspace active=1 occupied=1\n\
             open-with shown=yes rows=pdf,firefox settled=no\n"
        );
        snapshot.open_with = snapshot.open_with.map(|card| OpenWithReport {
            settled: true,
            ..card
        });
        assert!(report(&snapshot).contains("\nopen-with shown=yes rows=pdf,firefox settled=yes\n"));
        snapshot.open_with = snapshot
            .open_with
            .map(|card| OpenWithReport { rows: None, ..card });
        assert!(report(&snapshot).contains("\nopen-with shown=yes rows=session settled=yes\n"));
    }

    /// A framebuffer and a runtime behind a lock, which is what the compositor
    /// hands the control thread.
    struct Cleanup(std::path::PathBuf);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn temporary(what: &str) -> Cleanup {
        // Short, because a Unix socket path is bounded well below a path.
        Cleanup(std::env::temp_dir().join(format!(
            "tdc-{what}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )))
    }

    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    fn session(window: SurfaceKey) -> (Arc<Mutex<Runtime>>, Cleanup) {
        let frame = temporary("control-fb");
        let framebuffer = crate::framebuffer::Framebuffer::test_file(&frame.0, 240, 600, 240 * 4)
            .expect("test framebuffer");
        let mut runtime = Runtime::headless(framebuffer, 7);
        runtime
            .commit(
                window,
                crate::buffer::Surface::from_shm_pixels(
                    100,
                    100,
                    [1u8, 2, 3, 0].repeat(10_000),
                    crate::scene::SHM_XRGB8888,
                )
                .expect("test surface"),
            )
            .expect("commit");
        (Arc::new(Mutex::new(runtime)), frame)
    }

    /// A session with more than one window, which is what an ADDRESSED order
    /// needs: with one window on screen, acting on the focused one and acting
    /// on the one you named are the same act and prove nothing apart.
    fn session_of(windows: &[SurfaceKey]) -> (Arc<Mutex<Runtime>>, Cleanup) {
        let frame = temporary("control-fb");
        let framebuffer = crate::framebuffer::Framebuffer::test_file(&frame.0, 240, 600, 240 * 4)
            .expect("test framebuffer");
        let mut runtime = Runtime::new(framebuffer);
        for window in windows {
            runtime
                .commit(
                    *window,
                    crate::buffer::Surface::from_shm_pixels(
                        100,
                        100,
                        [1u8, 2, 3, 0].repeat(10_000),
                        crate::scene::SHM_XRGB8888,
                    )
                    .expect("test surface"),
                )
                .expect("commit");
        }
        (Arc::new(Mutex::new(runtime)), frame)
    }

    #[test]
    fn the_fixture_mints_handles_in_the_order_it_commits() {
        // Every wire literal in this module writes a handle by hand — `focus
        // @1` for the first window a fixture commits. That is only readable
        // because minting is in commit order, and only SAFE because this says
        // so: a change to where handles are minted would otherwise leave the
        // suite addressing whichever windows the new order happened to name,
        // with each test still green about the wrong one.
        let first = SurfaceKey {
            client: 1,
            object: 1,
        };
        let second = SurfaceKey {
            client: 1,
            object: 2,
        };
        let third = SurfaceKey {
            client: 2,
            object: 2,
        };
        let (runtime, _frame) = session_of(&[first, second, third]);
        let report = layout_of(&runtime);
        assert_eq!(handle_of(&report, first), 1, "{report}");
        assert_eq!(handle_of(&report, second), 2, "{report}");
        assert_eq!(handle_of(&report, third), 3, "{report}");
    }

    fn layout_of(runtime: &Mutex<Runtime>) -> String {
        let answered = answer(runtime, "layout");
        answered
            .strip_prefix("ok\n")
            .unwrap_or_else(|| panic!("layout did not answer ok: {answered}"))
            .to_string()
    }

    fn windows_in(report: &str) -> Vec<&str> {
        report
            .lines()
            .filter(|line| line.starts_with("window "))
            .collect()
    }

    fn record_for(report: &str, handle: u64) -> String {
        let wanted = format!("window id=@{handle} ");
        windows_in(report)
            .into_iter()
            .find(|line| line.starts_with(&wanted))
            .unwrap_or_else(|| panic!("no record for @{handle} in\n{report}"))
            .to_string()
    }

    /// The handle the report gives a window a test committed by key.
    ///
    /// Read out of the report rather than predicted from mint order, because
    /// that is what a caller does and because a test that hard-coded the order
    /// would pass while the report named something else entirely.
    fn handle_of(report: &str, key: SurfaceKey) -> u64 {
        // The FIELD, not a substring: `title` runs to the end of the line and
        // a client picks it, so a window titled `object=1:1` would otherwise
        // answer for one it is not. This module has a test about exactly that
        // kind of forgery, so its own helper should not be forgeable.
        let wanted = format!("object={}:{}", key.client, key.object);
        windows_in(report)
            .into_iter()
            .find(|line| line.split_whitespace().nth(2) == Some(wanted.as_str()))
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|field| field.strip_prefix("id=@"))
            .and_then(|handle| handle.parse().ok())
            .unwrap_or_else(|| panic!("no handle for {}:{} in\n{report}", key.client, key.object))
    }

    #[test]
    fn an_order_reaches_the_window_it_names_and_not_the_focused_one() {
        // The whole point of the addressed forms. `layout` handed out an id
        // per window and nothing consumed one, so a caller could read the
        // arrangement and then only act on whatever was focused — "put the
        // browser on 3" meant counting `focus right` presses and hoping
        // nothing moved in between.
        let first = SurfaceKey {
            client: 1,
            object: 1,
        };
        let second = SurfaceKey {
            client: 2,
            object: 2,
        };
        let (runtime, _frame) = session_of(&[first, second]);
        let socket = temporary("control-sock");
        serve(&socket.0, Arc::clone(&runtime), SocketPolicy::Private, None).expect("serve");

        // The LAST committed window is the focused one, so `first` is
        // deliberately not it: an order that quietly acted on the focused
        // window would move `second` and this would catch it.
        let before = ask(&socket.0, Request::Layout).expect("layout");
        assert!(
            record_for(&before, handle_of(&before, second)).contains("focused=true"),
            "the fixture does not focus the window this test assumes:\n{before}"
        );

        let named = handle_of(&before, first);
        ask(&socket.0, Request::SendWindow(named, 3)).expect("send");
        let after = ask(&socket.0, Request::Layout).expect("layout");
        assert!(
            record_for(&after, handle_of(&after, first)).contains("workspace=3"),
            "the named window did not move:\n{after}"
        );
        assert!(
            record_for(&after, handle_of(&after, second)).contains("workspace=1"),
            "the order moved the focused window instead:\n{after}"
        );
        // And the view did not follow it, which is `send`'s own rule.
        assert!(
            after.contains("workspace active=1 "),
            "sending a window moved the view:\n{after}"
        );
    }

    #[test]
    fn focusing_a_named_window_shows_the_workspace_it_is_on() {
        // `Layout::focus_key` only takes a leaf of the SHOWN workspace, so the
        // alternative to switching is not "focus it where it is" — it is
        // refusing. Focus that leaves the window invisible is not focus.
        let first = SurfaceKey {
            client: 1,
            object: 1,
        };
        let second = SurfaceKey {
            client: 2,
            object: 2,
        };
        let (runtime, _frame) = session_of(&[first, second]);
        let socket = temporary("control-sock");
        serve(&socket.0, Arc::clone(&runtime), SocketPolicy::Private, None).expect("serve");

        let listed = ask(&socket.0, Request::Layout).expect("layout");
        let named = handle_of(&listed, first);
        ask(&socket.0, Request::SendWindow(named, 4)).expect("send");
        ask(&socket.0, Request::FocusWindow(named)).expect("focus");
        let after = ask(&socket.0, Request::Layout).expect("layout");
        assert!(
            after.contains("workspace active=4 "),
            "focusing a hidden window did not show its workspace:\n{after}"
        );
        assert!(
            record_for(&after, handle_of(&after, first)).contains("focused=true"),
            "the named window is not the focused one:\n{after}"
        );
    }

    #[test]
    fn a_window_that_is_not_there_is_the_callers_mistake() {
        // `error`, not `unavailable`: a stale id is the caller's to fix, and
        // sending a script to go and look at the session for it is the wrong
        // instruction — the distinction the third status exists to draw.
        let window = SurfaceKey {
            client: 1,
            object: 1,
        };
        let (runtime, _frame) = session_of(&[window]);
        // 99 is a handle this session has not minted YET. It is not reserved
        // against the future — mint 99 windows and it names one — and that is
        // exactly right: what a handle promises is that it never comes BACK,
        // not that a number nobody has been given stays unusable forever.
        assert_eq!(
            answer(&runtime, "focus @99"),
            "error no window @99\n",
            "a stale id was reported as a broken compositor"
        );
        assert_eq!(answer(&runtime, "send @99 2"), "error no window @99\n");
        assert_eq!(answer(&runtime, "move @99 left"), "error no window @99\n");
        // And the client turns that into the refusal exit, not the absent one.
        assert_eq!(
            split_answer(&answer(&runtime, "focus @99"), false),
            Err(ControlFailure::Refused("no window @99".to_string()))
        );
    }

    #[test]
    fn focusing_a_named_window_actually_moves_the_focus() {
        // On the workspace ALREADY in view, which is the commonest case and
        // was the unguarded one: the first version of this test sent the
        // window to an empty workspace first, and `Layout::map` focuses what
        // it maps, so a bare workspace switch satisfied `focused=true` and
        // deleting the focus call left the suite green.
        let first = SurfaceKey {
            client: 1,
            object: 1,
        };
        let second = SurfaceKey {
            client: 2,
            object: 2,
        };
        let (runtime, _frame) = session_of(&[first, second]);
        let before = layout_of(&runtime);
        assert!(
            record_for(&before, handle_of(&before, second)).contains("focused=true"),
            "the fixture does not focus the window this test assumes:\n{before}"
        );

        assert_eq!(answer(&runtime, "focus @1"), "ok\n");
        let after = layout_of(&runtime);
        assert!(
            record_for(&after, handle_of(&after, first)).contains("focused=true"),
            "focus did not move to the named window:\n{after}"
        );
        assert!(
            record_for(&after, handle_of(&after, second)).contains("focused=false"),
            "two windows are focused at once:\n{after}"
        );
        // And the view did not wander, since it was already the right one.
        assert!(after.contains("workspace active=1 "), "{after}");
    }

    #[test]
    fn a_named_window_behind_a_fullscreen_one_is_revealed_not_lied_about() {
        // `Layout::focus_key` refuses a leaf on a workspace where a DIFFERENT
        // window is fullscreen. Composed by hand, that refusal was discarded:
        // the view moved, the named window stayed hidden and unfocused, and
        // the caller was told `ok` — the one answer wrong under every reading.
        // `activate_key` is the launcher's path and answers it, because
        // revealing a named window is an explicit request to see it.
        let hidden = SurfaceKey {
            client: 1,
            object: 1,
        };
        let covering = SurfaceKey {
            client: 2,
            object: 2,
        };
        let (runtime, _frame) = session_of(&[hidden, covering]);
        // `covering` is focused, so this makes it the workspace's fullscreen.
        assert_eq!(answer(&runtime, "fullscreen"), "ok\n");
        let before = layout_of(&runtime);
        assert!(
            record_for(&before, handle_of(&before, covering)).contains("fullscreen=true"),
            "the fixture did not go fullscreen:\n{before}"
        );

        assert_eq!(answer(&runtime, "focus @1"), "ok\n");
        let after = layout_of(&runtime);
        assert!(
            record_for(&after, handle_of(&after, hidden)).contains("focused=true"),
            "the named window was not focused:\n{after}"
        );
        assert!(
            record_for(&after, handle_of(&after, hidden)).contains("visible=true"),
            "the named window was focused but left invisible:\n{after}"
        );
        assert!(
            record_for(&after, handle_of(&after, covering)).contains("fullscreen=false"),
            "the covering window kept a fullscreen that hides the named one:\n{after}"
        );
    }

    #[test]
    fn a_window_the_layout_remembers_but_does_not_place_is_not_addressable() {
        // `homes` deliberately REMEMBERS an unmapped window so a client that
        // maps again lands where it was, so asking it alone answers for
        // windows that are in no tree. Asked that way, an order aimed at an
        // unmapped window reported `ok` for doing nothing — and, for `focus`,
        // moved the view to a workspace to show a window that is not there.
        //
        // Object ids apart from the handles, so `@1` in the three refusals
        // below is the handle and cannot be the object number.
        let window = SurfaceKey {
            client: 1,
            object: 51,
        };
        let other = SurfaceKey {
            client: 2,
            object: 52,
        };
        let (runtime, _frame) = session_of(&[window, other]);
        {
            let mut locked = runtime.lock().expect("runtime");
            locked.unmap(window).expect("unmap");
            assert_eq!(
                locked.control_snapshot().windows.len(),
                1,
                "the fixture did not actually unmap the window"
            );
        }
        assert_eq!(
            answer(&runtime, "focus @1"),
            "error no window @1\n",
            "an unmapped window was reported as addressable"
        );
        assert_eq!(answer(&runtime, "send @1 3"), "error no window @1\n");
        // `move` too. It is the one this path can most easily lose: the handle
        // RESOLVES here — the window is unmapped, not gone — so the refusal
        // has to come from `reveal` further down rather than from the lookup.
        assert_eq!(answer(&runtime, "move @1 left"), "error no window @1\n");
    }

    #[test]
    fn a_handle_whose_window_was_replaced_addresses_neither() {
        // The failure the whole migration is for, seen from the wire. A client
        // may destroy a surface and be handed the same object id for the next
        // one, so under the old address a caller holding `1:1` from an earlier
        // report would silently have started ordering a DIFFERENT window
        // about. Here the old name must find nothing, the new window must be
        // untouched, and every addressed verb must agree — a resolver that
        // fell back to "the nearest live window" would be invisible to a test
        // that only asks after an empty session.
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        let bystander = SurfaceKey {
            client: 2,
            object: 2,
        };
        let (runtime, _frame) = session_of(&[key, bystander]);
        let retired = handle_of(&layout_of(&runtime), key);
        {
            let mut locked = runtime.lock().expect("runtime");
            locked.remove(key).expect("remove");
            locked
                .commit(
                    key,
                    crate::buffer::Surface::from_shm_pixels(
                        100,
                        100,
                        [1u8, 2, 3, 0].repeat(10_000),
                        crate::scene::SHM_XRGB8888,
                    )
                    .expect("test surface"),
                )
                .expect("commit");
        }
        let report = layout_of(&runtime);
        let live = handle_of(&report, key);
        assert_ne!(
            live, retired,
            "the replacement inherited a dead name:\n{report}"
        );

        // Every verb, because each resolves the handle in its own arm.
        for order in [
            format!("focus @{retired}"),
            format!("send @{retired} 3"),
            format!("move @{retired} left"),
        ] {
            assert_eq!(
                answer(&runtime, &order),
                format!("error no window @{retired}\n"),
                "'{order}' reached a window"
            );
        }

        // And the replacement is where it was, on the workspace it was
        // committed to rather than the 3 the stale `send` asked for.
        let after = layout_of(&runtime);
        assert!(
            record_for(&after, live).contains("workspace=1 "),
            "a stale order moved the replacement:\n{after}"
        );
        assert!(
            record_for(&after, handle_of(&after, bystander)).contains("workspace=1 "),
            "a stale order moved a bystander:\n{after}"
        );
    }

    #[test]
    fn a_dialog_on_screen_is_refused_by_name_not_called_nonexistent() {
        // A portal dialog is drawn, routed input, and listed by `layout` —
        // and `Layout::float` takes it out of the tiling tree, so every
        // addressed order refuses it. Answering that refusal with "no window"
        // told a caller the id the report had just handed it was imaginary,
        // which is the one thing it could not act on: there is nothing to
        // spell differently. So the report says which windows those are, and
        // the refusal says why.
        //
        // Object ids apart from the handles: `@2` in the refusal below can
        // only be the dialog's handle, never its Wayland object number.
        let parent = SurfaceKey {
            client: 1,
            object: 41,
        };
        let dialog = SurfaceKey {
            client: 2,
            object: 42,
        };
        let (runtime, _frame) = session_of(&[parent, dialog]);
        {
            let mut locked = runtime.lock().expect("runtime");
            locked
                .export_foreign_toplevel(parent, "dialog-parent".to_string())
                .expect("export");
            let manager = crate::runtime::PortalManagerIdentity {
                client: 2,
                object: 20,
                generation: 1,
            };
            assert_eq!(
                locked.set_portal_parent(dialog, "dialog-parent", manager, 1),
                Ok(Some(parent)),
                "the fixture did not make a portal dialog"
            );
        }

        let report = layout_of(&runtime);
        assert!(
            record_for(&report, handle_of(&report, dialog)).contains("floating=true"),
            "the dialog is not reported as floating:\n{report}"
        );
        assert!(
            record_for(&report, handle_of(&report, parent)).contains("floating=false"),
            "a tiled window is reported as floating:\n{report}"
        );

        let refused = "error window @2 is floating and cannot be arranged\n";
        assert_eq!(answer(&runtime, "focus @2"), refused);
        assert_eq!(answer(&runtime, "send @2 3"), refused);
        assert_eq!(answer(&runtime, "move @2 left"), refused);
        // And a window that really is absent still gets the other answer, so
        // the two refusals stay apart rather than one swallowing the other.
        assert_eq!(answer(&runtime, "focus @99"), "error no window @99\n");
    }

    /// A parent and the child constrained to it, both mapped and grouped.
    fn family(runtime: &Mutex<Runtime>, parent: SurfaceKey, child: SurfaceKey) {
        let mut locked = runtime.lock().expect("runtime");
        assert_eq!(
            locked.set_local_parent(child, Some(parent)),
            Ok(Some(parent)),
            "the fixture did not make a family"
        );
    }

    /// What is on the glass. The report cannot answer this: it is computed
    /// from the tree rather than read off the published map, deliberately, so
    /// it says what the arrangement IS and not what was painted.
    fn screen(frame: &Cleanup) -> Vec<u8> {
        std::fs::read(&frame.0).expect("framebuffer")
    }

    #[test]
    fn an_addressed_move_actually_moves_the_window() {
        // The success path of `move <id> <direction>`, which had no test at
        // all: deleting `self.command(Command::Move(direction))` from
        // `control_move` left every one of the crate's tests green, since the
        // three that mention the addressed form all pin refusals.
        let first = SurfaceKey {
            client: 1,
            object: 1,
        };
        let second = SurfaceKey {
            client: 2,
            object: 2,
        };
        let (runtime, _frame) = session_of(&[first, second]);
        let before = layout_of(&runtime);
        let left_of = |report: &str, key: SurfaceKey| -> i32 {
            let record = record_for(report, handle_of(report, key));
            record
                .split_whitespace()
                .find_map(|field| field.strip_prefix("x="))
                .and_then(|x| x.parse().ok())
                .unwrap_or_else(|| panic!("no x in {record}"))
        };
        assert!(
            left_of(&before, first) < left_of(&before, second),
            "the fixture does not order the windows as this test assumes:\n{before}"
        );

        assert_eq!(answer(&runtime, "move @1 right"), "ok\n");
        let after = layout_of(&runtime);
        assert!(
            left_of(&after, first) > left_of(&after, second),
            "the named window did not move:\n{after}"
        );
    }

    #[test]
    fn an_addressed_order_reaches_the_glass_and_not_only_the_tree() {
        // The report is computed from the arrangement, so it says what the
        // layout IS whether or not anything was painted — which means every
        // assertion above this one would hold with the settle deleted. It
        // was: removing `self.settle(true)?` from `control_focus` and from
        // `control_send` left all of them green, and the screen kept showing
        // the old focus until something else repainted.
        let first = SurfaceKey {
            client: 1,
            object: 1,
        };
        let second = SurfaceKey {
            client: 2,
            object: 2,
        };
        let (runtime, frame) = session_of(&[first, second]);
        // A paint to compare against: the fixture's own commits have already
        // put something on the glass.
        let before = screen(&frame);
        assert!(before.iter().any(|byte| *byte != 0), "nothing was painted");

        // Focus moves the decoration, so the pixels have to change.
        assert_eq!(answer(&runtime, "focus @1"), "ok\n");
        let focused = screen(&frame);
        assert_ne!(
            focused, before,
            "an addressed focus changed the tree and not the screen"
        );

        // And a send, whose window leaves the shown workspace entirely.
        assert_eq!(answer(&runtime, "send @1 4"), "ok\n");
        let sent = screen(&frame);
        assert_ne!(
            sent, focused,
            "an addressed send changed the tree and not the screen"
        );
    }

    #[test]
    fn a_named_window_reaches_its_family_the_way_a_click_does() {
        // `reveal` follows `topmost_parented`, so naming the PARENT focuses
        // the constrained child on top of it. That is not this channel
        // inventing something: `focus_surface`, which is where a pointer click
        // lands, follows exactly the same chain, and `enforce_parent_focus`
        // would put focus back on the child anyway. Pinned because it is the
        // one place an addressed order acts on a window other than the one
        // named, and a caller reading `ok` deserves the rule written down.
        //
        // The parent's OBJECT ID is deliberately not its handle. Every fixture
        // in this module used to commit `1:1` first, so `parent=@1` held just
        // as well for a report that printed the Wayland object number — the
        // one thing `parent=` must not be. Object 7, committed first, is still
        // handle 1, and the two numbers can no longer be confused.
        let parent = SurfaceKey {
            client: 1,
            object: 7,
        };
        let child = SurfaceKey {
            client: 1,
            object: 2,
        };
        let elsewhere = SurfaceKey {
            client: 2,
            object: 2,
        };
        let (runtime, _frame) = session_of(&[parent, child, elsewhere]);
        family(&runtime, parent, child);
        // GROUPED, because that is the whole condition: `topmost_parented`
        // follows a child only where the two overlap, so side-by-side tiles
        // are unaffected and `focus <parent>` focuses the parent named.
        assert_eq!(answer(&runtime, "group"), "ok\n");
        assert_eq!(answer(&runtime, "focus @3"), "ok\n");

        assert_eq!(answer(&runtime, "focus @1"), "ok\n");
        let after = layout_of(&runtime);
        assert!(
            record_for(&after, handle_of(&after, child)).contains("focused=true"),
            "the family constraint was not applied:\n{after}"
        );
        // And the report says why, so the answer is predictable from it: the
        // child names its parent.
        assert!(
            record_for(&after, handle_of(&after, child)).contains("parent=@1 "),
            "the child does not name its parent:\n{after}"
        );
        assert!(
            record_for(&after, handle_of(&after, parent)).contains("parent= "),
            "a window with no parent claims one:\n{after}"
        );
    }

    #[test]
    fn an_addressed_move_on_a_family_moves_the_window_the_click_would() {
        // `reveal`'s `topmost_parented` was unpinned: deleting it left every
        // test green, because the `focus` case is over-determined —
        // `enforce_parent_focus` re-imposes inside the settle what `reveal`
        // had already chosen, so the assertion held either way. `move` is
        // where the two diverge, since `Command::Move` acts on the focused
        // window BEFORE any settle can correct the choice. Whichever window
        // `reveal` picks is the window that moves, so this is the test that
        // says which.
        let parent = SurfaceKey {
            client: 1,
            object: 1,
        };
        let child = SurfaceKey {
            client: 1,
            object: 2,
        };
        let other = SurfaceKey {
            client: 2,
            object: 2,
        };
        let (runtime, _frame) = session_of(&[parent, child, other]);
        family(&runtime, parent, child);
        assert_eq!(answer(&runtime, "group"), "ok\n");

        assert_eq!(answer(&runtime, "move @1 right"), "ok\n");
        let after = layout_of(&runtime);
        // The CHILD left the group, which is what clicking the parent and
        // pressing the chord does: the click lands on the child above it.
        assert!(
            record_for(&after, handle_of(&after, child)).contains("parent=@1 "),
            "the fixture lost the relationship:\n{after}"
        );
        let order: Vec<&str> = windows_in(&after)
            .into_iter()
            .filter_map(|line| line.split_whitespace().nth(1))
            .collect();
        assert_eq!(
            order,
            vec!["id=@1", "id=@3", "id=@2"],
            "a different window moved than the pointer would have moved"
        );
    }

    #[test]
    fn sending_a_window_where_it_already_is_is_not_a_failure() {
        // A caller that asks for a state and gets it has succeeded, and a
        // script that reaches a state then confirms it must not be told its
        // own success was an error. Unpinned before: deleting the check
        // turned this answer into `unavailable layout refused to send …`,
        // and no test noticed.
        let window = SurfaceKey {
            client: 1,
            object: 1,
        };
        let other = SurfaceKey {
            client: 2,
            object: 2,
        };
        let (runtime, _frame) = session_of(&[window, other]);
        assert_eq!(answer(&runtime, "send @1 1"), "ok\n");
        let after = layout_of(&runtime);
        assert!(
            record_for(&after, handle_of(&after, window)).contains("workspace=1 "),
            "the window that was already there moved:\n{after}"
        );

        // And the same for a window that is family, which is the case the
        // ordering turns on: a family shares a workspace, so asking for the
        // one it is on is always the already-there case and must not be
        // refused for a move that was never needed.
        let child = SurfaceKey {
            client: 1,
            object: 3,
        };
        {
            let mut locked = runtime.lock().expect("runtime");
            locked
                .commit(
                    child,
                    crate::buffer::Surface::from_shm_pixels(
                        100,
                        100,
                        [1u8, 2, 3, 0].repeat(10_000),
                        crate::scene::SHM_XRGB8888,
                    )
                    .expect("test surface"),
                )
                .expect("commit");
        }
        family(&runtime, window, child);
        assert_eq!(answer(&runtime, "send @3 1"), "ok\n");
    }

    #[test]
    fn the_family_refusal_names_a_window_that_can_actually_move() {
        // The refusal is the caller's only stated remedy, so it has to be one
        // that works. Naming the immediate parent of a child two deep hands
        // back a window refused for the same reason — a second dead end — so
        // it names the ROOT of the chain, which has no parent to follow.
        //
        // The object ids are deliberately not 1, 2, 3. Committed in this
        // order the handles ARE 1, 2, 3, so a fixture numbered to match would
        // let a refusal print the Wayland object id and still read `@1` —
        // the one number that must not appear where a handle belongs.
        let root = SurfaceKey {
            client: 1,
            object: 11,
        };
        let middle = SurfaceKey {
            client: 1,
            object: 12,
        };
        let leaf = SurfaceKey {
            client: 1,
            object: 13,
        };
        let (runtime, _frame) = session_of(&[root, middle, leaf]);
        family(&runtime, root, middle);
        family(&runtime, middle, leaf);

        assert_eq!(
            answer(&runtime, "send @3 3"),
            "error window @3 follows @1; send that one\n"
        );
        // And the remedy works, taking the whole chain with it.
        assert_eq!(answer(&runtime, "send @1 3"), "ok\n");
        let after = layout_of(&runtime);
        for window in [root, middle, leaf] {
            assert!(
                record_for(&after, handle_of(&after, window)).contains("workspace=3 "),
                "the family did not travel together:\n{after}"
            );
        }
    }

    #[test]
    fn a_family_that_cannot_move_at_all_says_so_in_one_refusal() {
        // A portal dialog can be a PARENT — DESIGN §"A floating portal parent
        // supplies its retained workspace" contemplates exactly that — and
        // `Layout::float` has taken it out of the tree. So the family root a
        // refusal points at can itself be unarrangeable, and naming it would
        // hand the caller a second, different refusal and no window that
        // works. One answer says the whole thing instead.
        // Object ids that are not the handles: committed in this order the
        // child is `@1` and the dialog `@2`, so a refusal that printed a
        // Wayland object number instead would now say `@21` and be caught.
        let dialog = SurfaceKey {
            client: 2,
            object: 22,
        };
        let child = SurfaceKey {
            client: 1,
            object: 21,
        };
        let (runtime, _frame) = session_of(&[child, dialog]);
        {
            let mut locked = runtime.lock().expect("runtime");
            let manager = crate::runtime::PortalManagerIdentity {
                client: 2,
                object: 20,
                generation: 1,
            };
            // No export by that handle, so the dialog stands alone: floated,
            // and with no parent of its own to be the root instead.
            assert_eq!(
                locked.set_portal_parent(dialog, "no-such-handle", manager, 1),
                Ok(None),
                "the fixture gave the dialog a parent"
            );
            assert_eq!(
                locked.set_local_parent(child, Some(dialog)),
                Ok(Some(dialog)),
                "the fixture did not parent the child to the dialog"
            );
        }
        let report = layout_of(&runtime);
        assert!(
            record_for(&report, handle_of(&report, dialog)).contains("floating=true"),
            "the fixture's root is not floating:\n{report}"
        );
        assert!(
            record_for(&report, handle_of(&report, child)).contains("parent=@2 "),
            "the fixture's child does not follow the dialog:\n{report}"
        );

        assert_eq!(
            answer(&runtime, "send @1 3"),
            "error window @1 follows @2, which is floating and cannot be \
             arranged\n"
        );
    }

    #[test]
    fn side_by_side_tiles_are_not_a_family_to_follow() {
        // The other half of the rule above, and the commoner arrangement:
        // `topmost_parented` follows a child only where the two OVERLAP, so a
        // parent tiled beside its child is focused as named. Pinned so a
        // widening of the follow rule cannot pass as the existing behaviour.
        let parent = SurfaceKey {
            client: 1,
            object: 1,
        };
        let child = SurfaceKey {
            client: 1,
            object: 2,
        };
        let (runtime, _frame) = session_of(&[parent, child]);
        family(&runtime, parent, child);

        assert_eq!(answer(&runtime, "focus @1"), "ok\n");
        let after = layout_of(&runtime);
        assert!(
            record_for(&after, handle_of(&after, parent)).contains("focused=true"),
            "a split tile followed its child anyway:\n{after}"
        );
    }

    #[test]
    fn a_window_that_cannot_leave_its_parent_is_told_so_not_told_ok() {
        // `enforce_parent_layout` runs inside the `settle` an addressed `send`
        // performs, and it puts a mapped child back on its parent's workspace.
        // So the move was made and unmade inside one request while the caller
        // was told `ok` — the window it asked about had not moved, and reading
        // the report afterwards was the only way to find out.
        //
        // Object ids apart from the handles, so `@1`/`@2` in the refusal below
        // can only have come from the handle map.
        let parent = SurfaceKey {
            client: 1,
            object: 31,
        };
        let child = SurfaceKey {
            client: 1,
            object: 32,
        };
        let (runtime, _frame) = session_of(&[parent, child]);
        family(&runtime, parent, child);

        assert_eq!(
            answer(&runtime, "send @2 3"),
            "error window @2 follows @1; send that one\n"
        );
        let after = layout_of(&runtime);
        assert!(
            record_for(&after, handle_of(&after, child)).contains("workspace=1 "),
            "the refused send moved the window anyway:\n{after}"
        );

        // And the instruction the refusal gives actually works: sending the
        // PARENT takes the family, because the same repair follows it there.
        assert_eq!(answer(&runtime, "send @1 3"), "ok\n");
        let moved = layout_of(&runtime);
        assert!(
            record_for(&moved, handle_of(&moved, parent)).contains("workspace=3 "),
            "the parent did not move:\n{moved}"
        );
        assert!(
            record_for(&moved, handle_of(&moved, child)).contains("workspace=3 "),
            "the child did not follow its parent:\n{moved}"
        );
    }

    #[test]
    fn a_window_whose_parent_is_gone_can_be_sent_after_all() {
        // The refusal above holds only while the relationship does, and it is
        // the compositor that ends one: `reparent_around_unmap` runs on every
        // unmap, so closing the parent leaves the child with no parent to
        // follow. Pinned because the refusal reads `toplevel_parent` directly
        // and would otherwise be trusting that rule silently — a window held
        // by a family that no longer exists could not be moved at all, and
        // the report would show no reason, an unmapped parent being absent
        // from it.
        let parent = SurfaceKey {
            client: 1,
            object: 1,
        };
        let child = SurfaceKey {
            client: 1,
            object: 2,
        };
        let (runtime, _frame) = session_of(&[parent, child]);
        family(&runtime, parent, child);
        runtime
            .lock()
            .expect("runtime")
            .unmap(parent)
            .expect("unmap");

        assert_eq!(answer(&runtime, "send @2 3"), "ok\n");
        let after = layout_of(&runtime);
        assert!(
            record_for(&after, handle_of(&after, child)).contains("workspace=3 "),
            "the child was held by a parent that is gone:\n{after}"
        );
    }

    #[test]
    fn a_dismissed_dialog_is_gone_rather_than_floating() {
        // `unmap` leaves portal membership alone, so asking the set alone said
        // "floating" about a window that is not on screen and not in the
        // report. A caller told that would go looking for a window to close.
        let parent = SurfaceKey {
            client: 1,
            object: 1,
        };
        let dialog = SurfaceKey {
            client: 2,
            object: 2,
        };
        let (runtime, _frame) = session_of(&[parent, dialog]);
        {
            let mut locked = runtime.lock().expect("runtime");
            locked
                .export_foreign_toplevel(parent, "gone-parent".to_string())
                .expect("export");
            let manager = crate::runtime::PortalManagerIdentity {
                client: 2,
                object: 20,
                generation: 1,
            };
            assert_eq!(
                locked.set_portal_parent(dialog, "gone-parent", manager, 1),
                Ok(Some(parent))
            );
            locked.unmap(dialog).expect("unmap");
        }
        let report = layout_of(&runtime);
        assert!(
            !report.contains("id=@2 "),
            "an unmapped dialog is still reported:\n{report}"
        );
        assert_eq!(
            answer(&runtime, "focus @2"),
            "error no window @2\n",
            "a window that is gone was called floating"
        );
    }

    #[test]
    fn the_layout_disagreeing_with_itself_is_not_the_callers_fault() {
        // A workspace outside 1-9 cannot cross the wire — `workspace` bounds
        // it while parsing — so reaching the layout's refusal means the
        // arrangement contradicted the `is_arranged` it just answered. That
        // is `unavailable`: telling a caller to fix a request they could not
        // have sent is the wrong instruction.
        let window = SurfaceKey {
            client: 1,
            object: 1,
        };
        let (runtime, _frame) = session_of(&[window]);
        let named = handle_of(&layout_of(&runtime), window);
        let refused = apply(
            &mut runtime.lock().expect("runtime"),
            Request::SendWindow(named, 42),
        )
        .expect_err("an impossible workspace was accepted");
        assert!(
            refused.contains("layout refused"),
            "refused for the wrong reason: {refused}"
        );
        // And the parser refuses the same number before the runtime ever sees
        // it. Spelled `@1`, because `send 1:1 42` would now be refused for its
        // FIRST argument and prove nothing about the second.
        let refused = Request::parse("send @1 42").expect_err("42 parsed");
        assert!(
            refused.contains("workspace"),
            "an out-of-range workspace was refused for the wrong reason: \
             {refused}"
        );
    }

    #[test]
    fn an_overloaded_verb_tells_its_forms_apart_by_shape() {
        // An id begins `@` and nothing else in this grammar does, so the two
        // forms need no argument counting. A word beginning `@` that is not an
        // id is an error rather than a fall-through: `send @x 3` has to
        // complain about the id and not about a workspace number.
        //
        // Counting would not even be available for `send`, which is the point
        // of the sigil: `send 7` is a complete request already, so a bare
        // number could not be told from a workspace without guessing which
        // the caller meant.
        assert_eq!(Request::parse("focus @5"), Ok(Request::FocusWindow(5)));
        assert_eq!(
            Request::parse("focus left"),
            Ok(Request::Focus(Direction::Left))
        );
        assert_eq!(Request::parse("send 3"), Ok(Request::Send(3)));
        assert_eq!(Request::parse("send @5 3"), Ok(Request::SendWindow(5, 3)));
        assert_eq!(Request::parse("move up"), Ok(Request::Move(Direction::Up)));
        assert_eq!(
            Request::parse("move @5 up"),
            Ok(Request::MoveWindow(5, Direction::Up))
        );

        // A bare number stays the workspace form, so the two cannot collide.
        assert_eq!(Request::parse("send 7"), Ok(Request::Send(7)));

        // `@@5` is in the list because one sigil is the whole rule: a caller
        // building an id by pasting `@` onto a number already read from a
        // report would otherwise silently address window 5.
        for wrong in [
            "send @x 3",
            "focus @",
            "focus @5:2",
            "focus @@5",
            "move @1@2 left",
        ] {
            let refused = Request::parse(wrong).expect_err("a bad id parsed");
            assert!(
                refused.contains("window id"),
                "'{wrong}' was refused for the wrong reason: {refused}"
            );
        }
        // A named form still refuses a bad SECOND argument AS the second
        // argument. These read `@5` and not `1:5` on purpose: spelled the old
        // way they are refused for their first word, and would pass while
        // saying nothing about the workspace or direction they claim to pin.
        let refused = Request::parse("send @5 99").expect_err("99 parsed");
        assert!(
            refused.contains("workspace"),
            "a bad workspace was refused for the wrong reason: {refused}"
        );
        let refused = Request::parse("move @5 sideways").expect_err("parsed");
        assert!(
            refused.contains("direction"),
            "a bad direction was refused for the wrong reason: {refused}"
        );
        // And the trailing-argument rule still holds over the longer forms.
        assert!(Request::parse("send @5 3 4").is_err());

        // An `@` that is not the FIRST character is not an attempt to name a
        // window. `contains` here instead of `starts_with` would swallow the
        // word and answer with an id complaint about an argument whose actual
        // problem is that it is not a direction.
        let refused = Request::parse("move 1@2 left").expect_err("parsed");
        assert!(
            refused.contains("direction"),
            "a malformed direction was read as an id: {refused}"
        );
        let refused = Request::parse("send 1@2").expect_err("parsed");
        assert!(
            refused.contains("workspace"),
            "a malformed workspace was read as an id: {refused}"
        );
    }

    #[test]
    fn the_address_this_channel_used_to_take_says_so() {
        // `client:object` was the address one increment ago. A caller working
        // from an old note or an old report gets told the FORM is retired,
        // rather than told its workspace number is unreadable — which would
        // send it to correct the one word in the line that is right.
        for wrong in ["send 1:5 3", "focus 1:5", "move 1:5 left", "send 12:7"] {
            let refused = Request::parse(wrong).expect_err("a retired id parsed");
            assert!(
                refused.contains("retired") && refused.contains("@12"),
                "'{wrong}' was refused for the wrong reason: {refused}"
            );
        }
        // Only the shape that WAS an address, and only where one could have
        // been written. Everything below keeps its OWN complaint: a word that
        // never looked like an address, a half of one, and — the inversion
        // this is most easily got wrong by — a second argument, where the
        // caller spelled the window correctly and fumbled the other word.
        for (wrong, expected) in [
            ("send a:b", "workspace"),
            ("focus :5", "direction"),
            ("send 1: 3", "workspace"),
            ("workspace 1:5", "workspace"),
            ("send @1 1:5", "workspace"),
            ("move @1 1:5", "direction"),
        ] {
            let refused = Request::parse(wrong).expect_err("parsed");
            assert!(
                refused.contains(expected) && !refused.contains("retired"),
                "'{wrong}' should complain about the {expected}: {refused}"
            );
        }
    }

    #[test]
    fn an_id_is_digits_and_nothing_a_number_parser_would_forgive() {
        // `u64::from_str` accepts a leading `+` and any number of leading
        // zeros, so `@+5` and `@005` would both be window 5 without this —
        // a second and third spelling of one address, arrived at silently.
        // That is the same failure `@@5` is refused for, and worse: a caller
        // pasting `@` onto a signed number would never learn it had been
        // forgiven, and two callers would disagree about what they addressed.
        for wrong in ["focus @+5", "focus @005", "focus @0", "focus @-1"] {
            let refused = Request::parse(wrong).expect_err("a lax id parsed");
            assert!(
                refused.contains("is not a window id"),
                "'{wrong}' was refused for the wrong reason: {refused}"
            );
        }
        // And the one spelling that is an id still is, at both ends of the
        // range a report can print.
        assert_eq!(Request::parse("focus @5"), Ok(Request::FocusWindow(5)));
        assert_eq!(Request::parse("focus @1"), Ok(Request::FocusWindow(1)));
        assert_eq!(
            Request::parse("focus @10"),
            Ok(Request::FocusWindow(10)),
            "a zero that is not the LEADING digit is an ordinary digit"
        );
    }

    #[test]
    fn an_app_id_is_one_word_however_the_client_spells_it() {
        // Every field before `title` has to be a single token, because only
        // the last one may run to the end of the line. A client picks this
        // string, so a space in it would put the fields after it somewhere no
        // reader expects — the same objection `clean_title` answers, needing
        // a different answer because the position is different.
        assert_eq!(
            clean_app_id(Some("org.mozilla.firefox")),
            "org.mozilla.firefox"
        );
        assert_eq!(clean_app_id(None), "", "absent must be an empty value");
        assert_eq!(clean_app_id(Some("two words")), "two_words");
        assert_eq!(clean_app_id(Some("a\tb\nc")), "a_b_c");
        // The characters `reportable` refuses go the same way, for its
        // reasons: a paragraph separator ends a line for readers that are not
        // `str::lines`, and a bidi override changes how a record READS.
        assert_eq!(clean_app_id(Some("a\u{2029}b")), "a_b");
        assert_eq!(clean_app_id(Some("a\u{202e}b")), "a_b");
        // Ordinary text in other scripts survives, as it must.
        assert_eq!(
            clean_app_id(Some("организация.браузер")),
            "организация.браузер"
        );
        // And it is bounded, like the title.
        assert_eq!(
            clean_app_id(Some(&"x".repeat(500))).chars().count(),
            TITLE_LIMIT
        );
    }

    #[test]
    fn an_app_id_cannot_steer_a_reader_to_the_wrong_title() {
        // An app id may contain `=` — nothing in the grammar forbids it, and
        // forbidding it would mangle an ordinary value for no gain. So a
        // client can put the text `title=` in its OWN field. A reader that
        // hunts for the first `title=` anywhere in the line finds the
        // client's; one that takes `" title="`, the way the record is
        // written, does not. The second field a client chooses is what makes
        // this reachable, so it is pinned rather than left to a comment.
        let window = SurfaceKey {
            client: 1,
            object: 1,
        };
        let (runtime, _frame) = session_of(&[window]);
        {
            let mut locked = runtime.lock().expect("runtime");
            locked
                .set_application_id(window, "x title=forged")
                .expect("app id");
            locked.set_title(window, "real").expect("title");
        }
        let listed = layout_of(&runtime);
        let record = record_for(&listed, handle_of(&listed, window));
        let honest = record
            .split_once(" title=")
            .map(|(_, title)| title)
            .expect("title field");
        assert_eq!(honest, "real", "the app id captured the title: {record}");
        // The forged text survives in the field the client owns, as it must:
        // a client may SAY anything, it may not become another field.
        assert!(record.contains("app_id=x_title=forged "), "{record}");
    }

    #[test]
    fn the_report_says_how_many_records_follow_it() {
        // §15 named a limit it did not close: a body abandoned BETWEEN
        // records reads as a complete, shorter report. The terminator check
        // catches a body that stops mid-record; this is what catches one that
        // stops cleanly at a record boundary, which is the case that was left
        // standing — including the degenerate one, an `ok` with no records at
        // all where there should have been some.
        let first = SurfaceKey {
            client: 1,
            object: 1,
        };
        let second = SurfaceKey {
            client: 2,
            object: 2,
        };
        let (runtime, _frame) = session_of(&[first, second]);
        let report =
            match apply(&mut runtime.lock().expect("runtime"), Request::Layout).expect("layout") {
                Answer::Report(report) => report,
                _ => panic!("layout did not answer with a report"),
            };
        assert!(
            report.starts_with("output width=240 height=600 cursor_deadlines=")
                && report.contains(" windows=2\n"),
            "the count does not lead the report:\n{report}"
        );
        assert_eq!(
            windows_in(&report).len(),
            2,
            "the count and the records disagree:\n{report}"
        );
    }

    #[test]
    fn the_report_names_a_window_by_what_its_client_calls_itself() {
        // An id is stable while a window lives but is a Wayland object number:
        // it means nothing to a person and differs every boot. This is the
        // field an agent told to move "the browser" can actually match on.
        let window = SurfaceKey {
            client: 1,
            object: 1,
        };
        let (runtime, _frame) = session_of(&[window]);
        {
            let mut runtime = runtime.lock().expect("runtime");
            runtime
                .set_application_id(window, "org.mozilla.firefox")
                .expect("app id");
        }
        let report =
            match apply(&mut runtime.lock().expect("runtime"), Request::Layout).expect("layout") {
                Answer::Report(report) => report,
                _ => panic!("layout did not answer with a report"),
            };
        assert!(
            record_for(&report, handle_of(&report, window)).contains("app_id=org.mozilla.firefox "),
            "the report does not carry the client's own name:\n{report}"
        );
        // `title` stays last, so the app id has to sit before it and the
        // title's run-to-end-of-line rule is untouched.
        let record = record_for(&report, handle_of(&report, window));
        let app_at = record.find(" app_id=").expect("app id field");
        let title_at = record.find(" title=").expect("title field");
        assert!(app_at < title_at, "app_id must precede title: {record}");
    }

    #[test]
    fn a_request_crosses_a_real_socket_and_moves_the_session() {
        // The whole path, through the kernel: the bind, the accept, the line,
        // the parse, the command, and the answer. Every unit below this is a
        // piece of it, and none of them proves the pieces are joined up.
        let window = SurfaceKey {
            client: 1,
            object: 1,
        };
        let (runtime, _frame) = session(window);
        let socket = temporary("control-sock");
        serve(&socket.0, Arc::clone(&runtime), SocketPolicy::Private, None).expect("serve");

        // THE QUESTION. One window, on workspace 1, which is where a session
        // starts and what the strip would be showing.
        let report = ask(&socket.0, Request::Layout).expect("layout");
        assert!(
            report.contains("workspace active=1 occupied=1\n"),
            "layout did not report the workspace in view:\n{report}"
        );
        assert!(
            report.contains("window id=@1 object=1:1 workspace=1 "),
            "layout did not report the window:\n{report}"
        );
        assert!(report.contains("focused=true"), "{report}");

        // AN ORDER, and the session moved: read back through the same socket
        // rather than out of the runtime, since what a caller can SEE is the
        // whole of what this surface promises.
        assert_eq!(ask(&socket.0, Request::Workspace(2)), Ok(String::new()));
        let report = ask(&socket.0, Request::Layout).expect("layout");
        assert!(
            report.contains("workspace active=2 occupied=1\n"),
            "the switch did not take:\n{report}"
        );
        // The WINDOW stayed where it was — a switch shows a workspace, it does
        // not carry anything to it.
        assert!(
            report.contains("window id=@1 object=1:1 workspace=1 "),
            "{report}"
        );
        assert!(
            report.contains("visible=false"),
            "a window on another workspace is not on screen:\n{report}"
        );
        assert_eq!(
            runtime
                .lock()
                .expect("runtime")
                .control_snapshot()
                .active_workspace,
            2
        );

        // And the accept loop OUTLIVED both, which one connection cannot say.
        assert_eq!(ask(&socket.0, Request::Workspace(1)), Ok(String::new()));
        assert_eq!(ask(&socket.0, Request::Send(3)), Ok(String::new()));
        let report = ask(&socket.0, Request::Layout).expect("layout");
        assert!(
            report.contains("window id=@1 object=1:1 workspace=3 "),
            "the window did not go to workspace 3:\n{report}"
        );
        // The view did NOT follow it, which is what `send` means here and what
        // the keyboard's own `MoveToWorkspace` has always done: the window
        // goes, the operator stays. Worth pinning rather than assuming — it is
        // the one answer in this vocabulary a caller could reasonably expect
        // the other way round, and the help text says which it is.
        assert!(
            report.contains("workspace active=1 "),
            "sending a window carried the view with it:\n{report}"
        );
        assert!(
            report.contains("window id=@1 object=1:1 workspace=3 ")
                && report.contains("visible=false"),
            "the window did not go on without the view:\n{report}"
        );

        // FULLSCREEN is the arrangement's fact, not the renderer's. Made
        // fullscreen where it is, then looked at from another workspace: the
        // renderer's own flag is false for a window nobody is looking at, so
        // reporting that one would say `fullscreen=false` for a window whose
        // rectangle covers the whole output and leave the overlap it makes
        // with its neighbours unexplained.
        assert_eq!(ask(&socket.0, Request::Workspace(3)), Ok(String::new()));
        assert_eq!(ask(&socket.0, Request::Fullscreen), Ok(String::new()));
        let report = ask(&socket.0, Request::Layout).expect("layout");
        assert!(
            report.contains("visible=true focused=true fullscreen=true"),
            "the window did not go fullscreen where it is:\n{report}"
        );
        assert_eq!(ask(&socket.0, Request::Workspace(1)), Ok(String::new()));
        let report = ask(&socket.0, Request::Layout).expect("layout");
        assert!(
            report.contains("fullscreen=true"),
            "a hidden fullscreen window reported as an ordinary tile:\n{report}"
        );
        assert!(report.contains("visible=false"), "{report}");

        // A REFUSAL is answered and the socket stays up, which is the shape a
        // caller with a typo leaves behind.
        assert_eq!(
            ask(&socket.0, Request::Workspace(1)),
            Ok(String::new()),
            "the socket stopped answering after a refusal"
        );
    }

    #[test]
    fn the_control_socket_is_private_to_the_session() {
        // The whole of the access control, so it is the whole of what this
        // proves: `connect(2)` wants write permission on the inode, and 0600
        // is what says only this uid has it.
        let window = SurfaceKey {
            client: 1,
            object: 1,
        };
        let (runtime, _frame) = session(window);
        let socket = temporary("control-mode");
        serve(&socket.0, runtime, SocketPolicy::Private, None).expect("serve");
        let mode = std::fs::metadata(&socket.0)
            .expect("stat control socket")
            .permissions()
            .mode()
            & 0o777;
        // The literal §15 specifies, not the constant under test: asserting
        // `CONTROL_MODE` passes for whatever `CONTROL_MODE` happens to say, so
        // a socket changed to 0666 would ship with the gate green. `socket.rs`
        // pins its own mode this way for the same reason.
        assert_eq!(mode, 0o600, "the control socket is not private");
        assert_eq!(SocketPolicy::Private.mode(), 0o600);
    }

    #[test]
    fn the_dedicated_control_socket_has_cross_uid_connect_permissions() {
        let (runtime, _frame) = session(SurfaceKey {
            client: 1,
            object: 1,
        });
        let socket = temporary("human-control-mode");
        serve(&socket.0, runtime, SocketPolicy::HumanSession, None).unwrap();
        assert_eq!(
            std::fs::metadata(&socket.0).unwrap().permissions().mode() & 0o777,
            0o666
        );
    }

    #[test]
    fn a_refusal_crosses_the_socket_as_a_refusal() {
        // The status line is what a script branches on, so the two answers
        // have to survive the wire differently — and the compositor must not
        // act on a request it refused.
        let window = SurfaceKey {
            client: 1,
            object: 1,
        };
        let (runtime, _frame) = session(window);
        let socket = temporary("control-refuse");
        serve(&socket.0, Arc::clone(&runtime), SocketPolicy::Private, None).expect("serve");
        // Straight onto the wire, since `Request` cannot spell a bad request:
        // this is the shape another program writing the protocol would send.
        let mut stream = UnixStream::connect(&socket.0).expect("connect");
        stream.write_all(b"dance\n").expect("write");
        let mut answer = String::new();
        stream.read_to_string(&mut answer).expect("read");
        assert_eq!(answer, "error no such request 'dance'; try 'help'\n");
        assert_eq!(
            runtime
                .lock()
                .expect("runtime")
                .control_snapshot()
                .active_workspace,
            1,
            "a refused request moved the session anyway"
        );
        // A request with no newline at all is still one request: a caller that
        // writes and shuts down is answered like one that terminates its line.
        let mut stream = UnixStream::connect(&socket.0).expect("connect");
        stream.write_all(b"workspace 2").expect("write");
        stream
            .shutdown(std::net::Shutdown::Write)
            .expect("shutdown");
        let mut answer = String::new();
        stream.read_to_string(&mut answer).expect("read");
        assert_eq!(answer, "ok\n");
        assert_eq!(
            runtime
                .lock()
                .expect("runtime")
                .control_snapshot()
                .active_workspace,
            2
        );
    }

    #[test]
    fn a_refused_report_sends_no_partial_success_and_can_be_retried() {
        let first = SurfaceKey {
            client: 1,
            object: 1,
        };
        let second = SurfaceKey {
            client: 2,
            object: 2,
        };
        let (runtime, _frame) = session_of(&[first, second]);
        {
            let mut locked = runtime.lock().unwrap();
            locked.set_dmabuf_test_mode(true);
            locked.set_application_id(first, "test id").unwrap();
            locked.set_title(second, &"界".repeat(TITLE_LIMIT)).unwrap();
            locked
                .command(Command::SetPresentation(Presentation::Tabbed))
                .unwrap();
        }
        let exchange = |verb: &[u8], attempts| {
            let (server, mut client) = UnixStream::pair().unwrap();
            client.write_all(verb).unwrap();
            runtime.lock().unwrap().admission = Alloc::new(attempts);
            let policy = Alloc::UNLIMITED;
            converse(&policy, server, &runtime, None, false, None).unwrap();
            let mut answer = String::new();
            client.read_to_string(&mut answer).unwrap();
            answer
        };
        assert_eq!(exchange(b"lock-state\n", 0), NO_MEMORY);
        assert_eq!(exchange(b"lock-state\n", 1), "ok\nunlocked\n");
        for verb in [b"layout\n", b"dmabuf\n"] {
            let expected = exchange(verb, usize::MAX);
            assert!(expected.starts_with("ok\n"));
            assert!(expected.contains("app_id=test_id"));
            assert!(expected.contains("windows=2\n"));
            assert_eq!(exchange(verb, 1), NO_MEMORY);
            // Refuse at each growth point, including after partial output.
            let mut attempts = 0;
            loop {
                let reply = exchange(verb, attempts);
                if reply == expected {
                    break;
                }
                assert_eq!(reply, NO_MEMORY);
                assert!(attempts < 64);
                attempts += 1;
            }
            assert_eq!(exchange(verb, attempts - 1), NO_MEMORY);
            assert_eq!(exchange(verb, usize::MAX), expected);
        }
    }

    #[test]
    fn request_storage_preserves_exact_byte_limits_and_the_first_line() {
        for (prefix, limit) in [
            ("layout", REQUEST_LIMIT),
            ("grant ", GRANT_REQUEST_LIMIT),
            ("revoke ", GRANT_REQUEST_LIMIT),
        ] {
            let line = format!("{prefix}{}", " ".repeat(limit - prefix.len()));
            for suffix in ["", "\n", "\nignored", "x"] {
                let (mut server, mut client) = UnixStream::pair().unwrap();
                client.write_all(line.as_bytes()).unwrap();
                client.write_all(suffix.as_bytes()).unwrap();
                client.shutdown(std::net::Shutdown::Write).unwrap();
                let mut storage = [0; GRANT_REQUEST_LIMIT + 1];
                let result = read_request(&mut server, Instant::now() + IO_TIMEOUT, &mut storage);
                if suffix == "x" {
                    assert!(matches!(result, Err(ControlIo::Limit(bytes)) if bytes == limit));
                } else {
                    assert_eq!(result.unwrap(), line);
                }
            }
        }
    }

    #[test]
    fn parser_diagnostics_use_the_request_allowance() {
        let none = allocation::Alloc::new(0);
        for line in [
            "",
            "bad-verb",
            "launch Firefox",
            "grants workspace x",
            "grant sandbox default rw",
            "pointer 00000000000000000000000000000000 1 17000",
            "key bad",
            "workspace 10",
            "focus 2:3",
            "move @x left",
            "send",
            "present flat",
            "group extra",
        ] {
            assert_eq!(Request::parse_in(&none, line).unwrap_err(), "", "{line:?}");
            assert!(!Request::parse(line).unwrap_err().is_empty(), "{line:?}");
        }
    }

    #[test]
    fn a_control_refusal_can_run_out_of_room_then_serve_the_next_request() {
        let dir = crate::temp_dir::TempDir::new("td-ctl-refusal").unwrap();
        let frame =
            crate::framebuffer::Framebuffer::test_file(&dir.path().join("fb"), 8, 8, 32).unwrap();
        let runtime = Mutex::new(Runtime::headless(frame, 7));
        let exchange = |line: &[u8], attempts| {
            let (server, mut client) = UnixStream::pair().unwrap();
            client.write_all(line).unwrap();
            client.shutdown(std::net::Shutdown::Write).unwrap();
            let policy = crate::allocation::Alloc::new(attempts);
            converse(&policy, server, &runtime, None, false, None).unwrap();
            let mut body = String::new();
            client.read_to_string(&mut body).unwrap();
            body
        };
        // Enough room for the opening quote but not the offending word.
        let word = "x".repeat(800);
        let line = format!("workspace {word}\n");
        let expected = format!("error '{word}' is not a workspace number\n");
        for attempts in 0..=3 {
            let body = exchange(line.as_bytes(), attempts);
            if attempts < 2 {
                assert_eq!(body, "unavailable out of memory\n");
            } else {
                assert!(body == "unavailable out of memory\n" || body == expected);
            }
        }
        assert_eq!(exchange(line.as_bytes(), usize::MAX), expected);
        assert_eq!(
            exchange(&[255, b'\n'], 0),
            "error control request is not UTF-8\n"
        );
        assert_eq!(
            runtime.lock().unwrap().control_snapshot().active_workspace,
            1
        );
        assert_eq!(exchange(b"workspace 2", 0), "ok\n");
        assert_eq!(
            runtime.lock().unwrap().control_snapshot().active_workspace,
            2
        );
    }

    #[test]
    fn a_request_longer_than_the_limit_is_refused_rather_than_read() {
        let window = SurfaceKey {
            client: 1,
            object: 1,
        };
        let (runtime, _frame) = session(window);
        let socket = temporary("control-flood");
        serve(&socket.0, runtime, SocketPolicy::Private, None).expect("serve");
        let mut stream = UnixStream::connect(&socket.0).expect("connect");
        // No newline, so nothing bounds this but the limit itself.
        let flood = vec![b'x'; REQUEST_LIMIT * 4];
        // The write may fail once the far end gives up and closes, which is
        // the refusal arriving rather than a problem: what matters is that the
        // compositor stopped reading instead of buffering whatever came.
        let _ = stream.write_all(&flood);
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer);
        // Answered, and answered as a refusal: the caller learns the limit
        // rather than being left with an empty socket to interpret. Strictly,
        // with no `is_empty()` escape — the escape made this test pass with
        // the answer deleted altogether, which is the whole of what it is for.
        assert_eq!(
            answer, "error control request exceeds 1024 bytes\n",
            "a flood was not answered with the limit it broke"
        );
        // A grant's line takes its own bound, and only a grant's: one at
        // the longest directory is read whole, and one past it refused.
        let longest = format!("grant application firefox rw {}", "a".repeat(1024));
        for (line, exceeds) in [
            (longest.clone(), false),
            (
                format!("{longest}{}", "a".repeat(GRANT_REQUEST_LIMIT)),
                true,
            ),
        ] {
            let mut stream = UnixStream::connect(&socket.0).expect("connect");
            let _ = stream.write_all(format!("{line}\n").as_bytes());
            let mut answer = String::new();
            let _ = stream.read_to_string(&mut answer);
            assert_eq!(
                answer == "error control request exceeds 2048 bytes\n",
                exceeds,
                "{answer:?}"
            );
            assert!(answer.starts_with("error "), "{answer:?}");
        }
    }

    #[test]
    fn a_caller_that_trickles_cannot_hold_the_socket() {
        // The bound is on the CONVERSATION, not on one `read`. A socket
        // timeout restarts with every syscall, so a caller sending one byte
        // just inside it held this thread for the request limit times the
        // timeout — and the loop is serial, so that was every other caller's
        // wait too.
        //
        // Asked of `read_request` directly and with a deadline already spent,
        // rather than by trickling at a live socket and timing it: the
        // property is that the deadline ENDS the read, and a test that sleeps
        // its way to five seconds proves the same thing slower and flakier.
        let (mut mine, theirs) = UnixStream::pair().expect("pair");
        let mut theirs = theirs;
        // A partial request: bytes, but no newline, so nothing but the
        // deadline can end this read.
        mine.write_all(b"workspace 2").expect("write");
        let spent = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("a clock before the epoch of this process");
        let mut storage = [0; GRANT_REQUEST_LIMIT + 1];
        let refused = read_request(&mut theirs, spent, &mut storage)
            .expect_err("a spent deadline was read past");
        assert!(
            refused.to_string().contains("timed out"),
            "the deadline refused for the wrong reason: {refused}"
        );
        // With time left, the partial request waits for more bytes. The
        // remaining conversation budget now supplies the socket timeout.
        let live = Instant::now()
            .checked_add(Duration::from_millis(200))
            .expect("clock");
        let waited = read_request(&mut theirs, live, &mut storage)
            .expect_err("a partial line ended a request");
        assert!(!waited.to_string().is_empty());
    }

    #[test]
    fn the_answer_is_written_under_the_deadline_too() {
        // The write half of the same bound. `write_all` loops over partial
        // writes with no bound of its own, so a caller reading one byte at a
        // time keeps every write fast and the whole answer endless — and with
        // the accept loop serial that is every other caller's wait. Asked of
        // `write_answer` with the deadline already spent, for the reason the
        // read half is asked that way: the property is that the deadline ends
        // the write, not that a slow reader can be timed.
        let (_mine, mut theirs) = UnixStream::pair().expect("pair");
        let spent = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("a clock before the epoch of this process");
        let refused = write_answer(&mut theirs, b"ok\n", spent)
            .expect_err("a spent deadline was written past");
        assert!(
            refused.contains("timed out"),
            "the deadline refused for the wrong reason: {refused}"
        );
        // And with time left the same answer goes out, so what stopped it
        // above was the deadline and not the socket.
        let live = Instant::now()
            .checked_add(Duration::from_secs(30))
            .expect("clock");
        write_answer(&mut theirs, b"ok\n", live).expect("a live deadline refused a write");
    }

    #[test]
    fn an_answer_that_arrived_survives_the_error_that_followed_it() {
        // The compositor answers an over-long request and then closes with
        // the caller's unread bytes queued, which reaches the caller as an
        // error AFTER the refusal is already in hand. Discarding it there
        // turned an exit-2 refusal into exit 1 "there was no compositor" —
        // the very ambiguity the answer exists to prevent.
        //
        // Asked of `read_answer` directly: `ask` renders its own request, so
        // no request it can send provokes the close. A short read timeout
        // with the peer still open produces the same shape — bytes, then an
        // error — without a race to lose.
        let (mut mine, theirs) = UnixStream::pair().expect("pair");
        let mut theirs = theirs;
        theirs
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("timeout");
        mine.write_all(b"error control request exceeds 1024 bytes\n")
            .expect("write");
        let answer = read_answer(
            &crate::allocation::Alloc::UNLIMITED,
            &mut theirs,
            Vec::new(),
        )
        .expect("the answer was thrown away");
        assert_eq!(
            String::from_utf8(answer).expect("utf8"),
            "error control request exceeds 1024 bytes\n",
            "the read kept none of what had already arrived"
        );
        // And with nothing received, the error is still the answer.
        let (_empty, mut alone) = UnixStream::pair().expect("pair");
        alone
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("timeout");
        read_answer(&crate::allocation::Alloc::UNLIMITED, &mut alone, Vec::new())
            .expect_err("an empty read reported success");
    }

    #[test]
    fn a_truncated_report_is_not_a_short_one() {
        // A write can give up part way through a body — the deadline, or the
        // socket's own write timeout. Every record ends in a newline, so a
        // body that does not is one that stopped early, and reading it as a
        // complete, shorter report is exit 0 with windows missing.
        assert!(matches!(
            split_answer(
                "ok\noutput width=1 height=2 windows=1\nworkspace active=1 \
                 occupied=1\nwindow id=@1 object=1:1 works",
                true
            ),
            Err(ControlFailure::Unreachable(_))
        ));
        let empty = "output width=1 height=2 windows=0\nworkspace active=1 \
                     occupied=\nopen-with shown=no rows= settled=no\n";
        assert_eq!(
            split_answer(&format!("ok\n{empty}"), true),
            Ok(empty.to_string())
        );

        // The truncation the terminator cannot see: whole records, just not
        // all of them. Nothing about this body's SHAPE is wrong, which is why
        // the sender's own count is the only thing that can say so.
        let short = "ok\noutput width=1 height=2 windows=2\n\
                     workspace active=1 occupied=1\n\
                     open-with shown=no rows= settled=no\n\
                     window id=@1 object=1:1 workspace=1 x=0 y=0 width=1 \
                     height=1 \
                     visible=true focused=true fullscreen=false floating=false \
                     parent= app_id= title=\n";
        assert!(
            matches!(
                split_answer(short, true),
                Err(ControlFailure::Unreachable(_))
            ),
            "a report that lost a whole record read as a shorter one"
        );
        // And the degenerate case, an `ok` abandoned before its first record.
        assert!(matches!(
            split_answer(
                "ok\noutput width=1 height=2 windows=3\nworkspace active=1 \
                 occupied=1\nopen-with shown=no rows= settled=no\n",
                true
            ),
            Err(ControlFailure::Unreachable(_))
        ));
        // A body that declares nothing is not a report this client knows.
        assert!(matches!(
            split_answer("ok\nsomething else entirely\n", true),
            Err(ControlFailure::Unreachable(_))
        ));
    }

    #[test]
    fn a_report_cut_to_its_status_line_is_not_an_answered_question() {
        // The emptiest truncation there is, and the one the count could not
        // see on its own: a `layout` whose body never arrived is `ok\n`, which
        // is exactly what a successful ORDER answers. Judged without knowing
        // which was asked, it read as a working compositor with nothing on
        // screen — so the check is told what the request was.
        assert!(
            matches!(
                split_answer("ok\n", true),
                Err(ControlFailure::Unreachable(_))
            ),
            "a question answered with no body reported success"
        );
        assert_eq!(split_answer("ok\n", false), Ok(String::new()));
        // And the other direction: an order does not answer with a report, so
        // a body here is an answer this client does not understand.
        assert!(matches!(
            split_answer("ok\noutput width=1 height=2 windows=0\n", false),
            Err(ControlFailure::Unreachable(_))
        ));

        // A report owes its workspace line as well. It is derived from the
        // same arrangement the windows are, so a body carrying the output line
        // and the right window count but nothing from the bar is not a shorter
        // report — it is one that lost a record the count cannot count.
        assert!(
            matches!(
                split_answer("ok\noutput width=1 height=2 windows=0\n", true),
                Err(ControlFailure::Unreachable(_))
            ),
            "a report with no workspace line read as complete"
        );
        // And the open-with card's line after it: one cut there says nothing
        // of the card, which a reader waiting for it must not take as none.
        assert!(
            matches!(
                split_answer(
                    "ok\noutput width=1 height=2 windows=0\nworkspace active=1 occupied=1\n",
                    true
                ),
                Err(ControlFailure::Unreachable(_))
            ),
            "a report with no open-with line read as complete"
        );
        // Owed in its place: before the workspace line, or after a window,
        // it is not where a reader looks for it.
        for misplaced in [
            "ok\noutput width=1 height=2 windows=0\nopen-with shown=no rows= settled=no\n\
             workspace active=1 occupied=1\n",
            "ok\noutput width=1 height=2 windows=1\nworkspace active=1 occupied=1\n\
             window id=@1 object=1:1 workspace=1 x=0 y=0 width=1 height=1 \
             visible=true focused=true fullscreen=false floating=false \
             parent= app_id= title=\nopen-with shown=no rows= settled=no\n",
        ] {
            assert!(
                matches!(
                    split_answer(misplaced, true),
                    Err(ControlFailure::Unreachable(_))
                ),
                "{misplaced:?}"
            );
        }
        // Order matters too: the output line is what carries the count, so a
        // body that does not begin with it has nothing to check against.
        assert!(matches!(
            split_answer(
                "ok\nworkspace active=1 occupied=1\noutput width=1 height=2 \
                 windows=0\n",
                true
            ),
            Err(ControlFailure::Unreachable(_))
        ));
        // And the workspace line is owed in its PLACE, not merely somewhere:
        // asked with `any`, a report that carried it after the windows passed,
        // and the fields of a record are only findable because every record is
        // where the format says it is.
        assert!(
            matches!(
                split_answer(
                    "ok\noutput width=1 height=2 windows=1\n\
                     window id=@1 object=1:1 workspace=1 x=0 y=0 width=1 \
                     height=1 \
                     visible=true focused=true fullscreen=false floating=false \
                     parent= app_id= title=\n\
                     workspace active=1 occupied=1\n",
                    true
                ),
                Err(ControlFailure::Unreachable(_))
            ),
            "a report whose records are out of order read as complete"
        );
    }

    #[test]
    fn a_failed_accept_does_not_bury_the_caller_after_it() {
        let window = SurfaceKey {
            client: 1,
            object: 1,
        };
        let (runtime, _frame) = session(window);
        let refuse = || Err(io::Error::from(ErrorKind::ConnectionAborted));
        // A caller that hung up mid-answer closes with bytes unread, which
        // reaches this side as a reset rather than an end. Either is "no
        // answer" for what these assertions are about.
        let answer_of = |stream: &mut UnixStream| {
            let mut answer = String::new();
            let _ = stream.read_to_string(&mut answer);
            answer
        };

        // `socket::serve_connections` waits after each, so a few are enough.
        let (mine, theirs) = UnixStream::pair().expect("pair");
        let mut mine = mine;
        mine.write_all(b"workspace 2\n").expect("write");
        let connections = std::iter::repeat_with(refuse)
            .take(3)
            .chain(std::iter::once(Ok(theirs)));
        accept(connections, &runtime, SocketPolicy::Private);
        assert_eq!(
            answer_of(&mut mine),
            "ok\n",
            "a run of failed accepts buried the caller after it"
        );
        assert_eq!(
            runtime
                .lock()
                .expect("runtime")
                .control_snapshot()
                .active_workspace,
            2
        );
    }

    #[test]
    fn session_control_refuses_other_identities_before_changing_workspace() {
        let (runtime, _frame) = session(SurfaceKey {
            client: 1,
            object: 1,
        });
        let (mut caller, stream) = UnixStream::pair().unwrap();
        caller
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        caller.write_all(b"workspace 2\n").unwrap();
        accept(
            std::iter::once(Ok(stream)),
            &runtime,
            SocketPolicy::HumanSession,
        );
        let mut answer = String::new();
        if let Err(error) = caller.read_to_string(&mut answer) {
            assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        }
        let uid = crate::session::process_uid().unwrap();
        assert_eq!(answer, if uid == 1000 { "ok\n" } else { "" });
        assert_eq!(
            runtime.lock().unwrap().control_snapshot().active_workspace,
            if uid == 1000 { 2 } else { 1 }
        );
    }

    #[test]
    fn a_title_cannot_forge_a_record_for_a_reader_that_is_not_rust() {
        // `char::is_control` is category Cc and stops at it. These are not Cc
        // and every one of them either ends a line for some reader or changes
        // how the line reads for a person.
        for (character, what) in [
            ('\u{2028}', "line separator"),
            ('\u{2029}', "paragraph separator"),
            ('\u{202e}', "right-to-left override"),
            ('\u{2066}', "left-to-right isolate"),
            ('\u{200b}', "zero width space"),
            ('\u{feff}', "zero width no-break space"),
            ('\u{00ad}', "soft hyphen"),
        ] {
            assert!(
                !reportable(character),
                "{what} ({character:?}) survives into a record"
            );
            assert_eq!(clean_title(Some(&format!("a{character}b"))), "a b");
        }
        // And ordinary text in any script is NOT collapsed: this is a filter
        // on a named set, not an ASCII allowlist, because a window titled in
        // Japanese should still be identifiable in the report.
        for text in ["café", "日本語", "Ελληνικά", "x"] {
            assert_eq!(clean_title(Some(text)), text);
        }
    }

    #[test]
    fn the_compositors_own_failure_is_not_the_callers_fault() {
        // Two statuses for two different things to fix. A refusal says the
        // request was wrong; `unavailable` says the compositor could not, and
        // sending a script to check its spelling for a poisoned runtime is the
        // wrong instruction.
        assert_eq!(
            split_answer("unavailable compositor runtime is poisoned\n", true),
            Err(ControlFailure::Unreachable(
                "compositor runtime is poisoned".to_string()
            ))
        );
        assert_eq!(
            ControlFailure::Unreachable(String::new()).exit_code(),
            1,
            "the compositor's own failure exits as a bad request"
        );
        // A status line with no newline is not a status line. A compositor
        // killed mid-write would otherwise exit 0 with no report at all.
        assert!(matches!(
            split_answer("ok", true),
            Err(ControlFailure::Unreachable(_))
        ));
        assert!(matches!(
            split_answer("error truncated", true),
            Err(ControlFailure::Unreachable(_))
        ));

        // And the SERVER's half of the same claim, which the client's cannot
        // stand in for: answering the compositor's own failure as `error`
        // passed every assertion above. A poisoned runtime is the reachable
        // one of the two failures `answer` reports.
        let (runtime, _frame) = session(SurfaceKey {
            client: 7,
            object: 7,
        });
        let poisoned = Arc::clone(&runtime);
        let _ = thread::spawn(move || {
            let _held = poisoned.lock().expect("lock to poison");
            panic!("poisoning the runtime on purpose");
        })
        .join();
        assert!(runtime.is_poisoned(), "the runtime did not poison");
        let answered = answer(&runtime, "layout");
        assert!(
            answered.starts_with("unavailable "),
            "the compositor's own failure crossed as the caller's fault: {answered}"
        );
    }

    #[test]
    fn the_help_text_is_the_only_place_a_verb_can_hide() {
        // `USAGE` feeds `help()`, and this reads the PARSER's own arms out of
        // the source to walk the link the other way. Without it a verb added
        // to the match and not to `USAGE` ships undocumented, which is exactly
        // what a mutation demonstrated.
        //
        // What it reads is the ARMS of `match verb`. Dispatch moved out of
        // them is outside what it can see — a helper called from the
        // catch-all, a nested match inside an arm's body, a check before the
        // match — and each of those hides a verb from it. Reading the arms
        // is what makes it a source scan rather than a parser; closing that
        // class would mean parsing Rust here, and the answer to a verb
        // deliberately hidden from its own documentation is review, not a
        // better scanner.
        let source = include_str!("control.rs");
        let (parse, _) = source
            .split_once("        // Refused rather than ignored")
            .expect("the parser's match no longer ends where this looks");
        let (_, arms) = parse
            .split_once("let request = match verb {")
            .expect("the parser's match no longer begins where this looks");
        let mut found: Vec<String> = Vec::new();
        for line in arms.lines() {
            let line = line.trim();
            if !line.starts_with('"') {
                // The catch-all is the one arm that names no verb. Anything
                // else without a leading literal is an arm this scanner
                // cannot read — a guard arm, `other if other == "windows"`,
                // took a verb straight past the quoted-line filter and never
                // reached the arrow check below.
                assert!(
                    !line.contains("=>") || line.starts_with("other =>"),
                    "this scanner reads the arms of `match verb` one per line, \
                     each leading with a quoted verb except the catch-all, \
                     which it expects spelled `other =>`. It cannot read: \
                     {line}"
                );
                continue;
            }
            // Every literal in the arm's PATTERN, not just the first: read
            // one per arm, `"layout" | "windows" =>` hid the second verb and
            // shipped it undocumented with this test green. Stopping at `=>`
            // keeps a literal in an arm's BODY from counting as a verb; the
            // final arm's `format!` string is already out by the filter
            // above, which is a different exclusion doing different work.
            // Fail closed rather than skip. A pattern split across lines —
            // `"windows"` on one and `=> Request::Layout,` on the next — is
            // invisible to a scanner that reads one arm per line, and
            // skipping it hid a verb with this test green. The parser has one
            // arm per line; if that stops being true, this says so instead of
            // quietly reading less.
            let Some((pattern, _)) = line.split_once("=>") else {
                panic!("the parser's match no longer puts one arm on a line: {line}");
            };
            let mut rest = pattern;
            while let Some(open) = rest.find('"') {
                let Some(after) = rest.get(open + 1..) else {
                    break;
                };
                let Some((verb, tail)) = after.split_once('"') else {
                    break;
                };
                found.push(verb.to_string());
                assert!(
                    USAGE.iter().any(|(form, _)| form
                        .split_whitespace()
                        .next()
                        .is_some_and(|named| named == verb)),
                    "the parser takes '{verb}' and USAGE does not name it"
                );
                rest = tail;
            }
        }
        // SETS, not counts. A verb may carry more than one form — `focus`
        // takes a direction or a window id — so `USAGE` has more entries than
        // the parser has arms, and comparing lengths would either forbid the
        // overload or, with a count fudged to allow it, stop noticing a verb
        // documented and never implemented. The two directions are asked
        // separately above and here.
        let documented: BTreeSet<&str> = USAGE
            .iter()
            .filter_map(|(form, _)| form.split_whitespace().next())
            .collect();
        let taken: BTreeSet<&str> = found.iter().map(String::as_str).collect();
        assert_eq!(
            taken, documented,
            "the parser and USAGE no longer name the same verbs"
        );
    }

    #[test]
    fn the_client_tells_a_refusal_from_an_empty_room() {
        // Two statuses, because a typo and a session that is not running are
        // different things to have to fix.
        assert_eq!(split_answer("ok\n", false), Ok(String::new()));
        let empty = "output width=1 height=2 windows=0\nworkspace active=1 \
                     occupied=\nopen-with shown=no rows= settled=no\n";
        assert_eq!(
            split_answer(&format!("ok\n{empty}"), true),
            Ok(empty.to_string())
        );
        assert_eq!(
            split_answer("error no such request 'dance'\n", false),
            Err(ControlFailure::Refused(
                "no such request 'dance'".to_string()
            ))
        );
        assert_eq!(
            ControlFailure::Refused(String::new()).exit_code(),
            2,
            "a refusal is not the same exit as an unreachable compositor"
        );
        assert_eq!(ControlFailure::Unreachable(String::new()).exit_code(), 1);
        // Anything that is not a status line is a socket that is not this
        // protocol, which is the unreachable answer rather than a refusal.
        assert!(matches!(
            split_answer("hello\n", false),
            Err(ControlFailure::Unreachable(_))
        ));
        assert!(matches!(
            split_answer("", false),
            Err(ControlFailure::Unreachable(_))
        ));
    }

    #[test]
    fn an_application_request_names_one_application_in_the_registry_grammar() {
        assert_eq!(
            Request::parse("install firefox"),
            Ok(Request::Application {
                verb: CacheVerb::Install,
                name: ApplicationName::parse(Some("firefox"), "install").unwrap(),
            })
        );
        assert_eq!(
            Request::parse("launch firefox").unwrap().render(),
            "launch firefox"
        );
        let long = format!("status {}", "a".repeat(64));
        assert_eq!(Request::parse(&long).unwrap().render(), long);
        for (line, expected) in [
            ("install", "'install' needs an application name"),
            ("launch", "'launch' needs an application name"),
            ("remove Firefox", "'Firefox' is not an application name"),
            ("status ../firefox", "is not an application name"),
            ("delete-data -firefox", "is not an application name"),
            ("update firefox now", "'update' takes no argument 'now'"),
        ] {
            let error = Request::parse(line).unwrap_err();
            assert!(error.contains(expected), "'{line}': {error}");
        }
        assert!(Request::parse(&format!("status {}", "a".repeat(65))).is_err());
    }

    #[test]
    fn without_the_authority_an_application_request_is_refused() {
        let (runtime, _cleanup) = session(SurfaceKey {
            client: 1,
            object: 3,
        });
        for line in ["status firefox", "install firefox", "launch firefox"] {
            assert_eq!(
                answer(&runtime, line),
                "error application requests need the paired authority\n"
            );
        }
    }

    #[test]
    fn authority_reports_never_send_partial_success_and_actions_need_no_reply_allocation() {
        use crate::authority::CacheStatus;
        let (runtime, _frame) = session(SurfaceKey {
            client: 1,
            object: 3,
        });
        let (launcher, queued) = crate::authority::Queued::launcher();
        let exchange = |line: &str, attempts| {
            let (server, mut client) = UnixStream::pair().unwrap();
            client.write_all(line.as_bytes()).unwrap();
            converse(
                &Alloc::new(attempts),
                server,
                &runtime,
                None,
                false,
                Some(&launcher),
            )
            .unwrap();
            let mut answer = String::new();
            client.read_to_string(&mut answer).unwrap();
            answer
        };
        let worker = thread::spawn(move || {
            for _ in 0..2 {
                let (request, reply) = queued.grants(IO_TIMEOUT).unwrap();
                assert_eq!(request.verb, GrantVerb::List);
                reply
                    .send(GrantAnswer::Listed {
                        network: Some(GrantNetwork::Host),
                        rows: vec![
                            (GrantAccess::ReadOnly, "Pictures".into()),
                            (GrantAccess::ReadWrite, "x".repeat(900)),
                        ],
                    })
                    .unwrap();
            }
            for _ in 0..2 {
                let (verb, _, reply) = queued.cache(IO_TIMEOUT).unwrap();
                assert_eq!(verb, CacheVerb::Status);
                reply
                    .send(CacheAnswer::Status(CacheStatus {
                        operation: None,
                        last: Some((CacheVerb::Remove, Some("refused".into()))),
                        record: CacheRecord::Current(format!("name={}\n", "x".repeat(900))),
                    }))
                    .unwrap();
            }
            let (_, reply) = queued.grants(IO_TIMEOUT).unwrap();
            reply.send(GrantAnswer::Done(GrantOutcome::Added)).unwrap();
            let (verb, _, reply) = queued.cache(IO_TIMEOUT).unwrap();
            assert_eq!(verb, CacheVerb::Install);
            reply.send(CacheAnswer::Started).unwrap();
            queued
        });
        // Reserve the queued name and a prefix, then fail on a later row.
        let grants = "grants sandbox work\n";
        assert_eq!(exchange(grants, 2), NO_MEMORY);
        assert_eq!(
            exchange(grants, usize::MAX),
            format!("ok\nnetwork\thost\nro\tPictures\nrw\t{}\n", "x".repeat(900))
        );
        let status = "status firefox\n";
        assert_eq!(exchange(status, 2), NO_MEMORY);
        assert_eq!(
            exchange(status, usize::MAX),
            format!(
                "ok\noperation=none\nlast=remove\tfailed\trefused\nrecord=current\nname={}\n",
                "x".repeat(900)
            )
        );
        assert_eq!(
            exchange("grant application firefox ro Pictures\n", 2),
            "ok\nadded\n"
        );
        assert_eq!(exchange("install firefox\n", 1), "ok\n");
        let queued = worker.join().unwrap();
        assert_eq!(exchange("install firefox\n", 0), NO_MEMORY);
        assert!(queued.cache(Duration::ZERO).is_none());
    }

    #[test]
    fn roots_answer_reads_as_a_status_line_and_its_record() {
        use crate::authority::CacheStatus;
        let record = "format=1\nname=firefox\nkind=image\n".to_string();
        assert_eq!(cache_answer("firefox", CacheAnswer::Started), "ok\n");
        assert_eq!(
            cache_answer("firefox", CacheAnswer::Busy),
            "error an operation on firefox is already running\n"
        );
        assert!(cache_answer("firefox", CacheAnswer::Unstarted).starts_with("unavailable "));
        assert!(cache_answer("firefox", CacheAnswer::Live).starts_with("error "));
        assert!(cache_answer("firefox", CacheAnswer::Full).starts_with("unavailable "));
        assert!(cache_answer("firefox", CacheAnswer::Unread).starts_with("unavailable "));
        for (status, body) in [
            (
                CacheStatus {
                    operation: None,
                    last: None,
                    record: CacheRecord::Unread,
                },
                "ok\noperation=none\nlast=none\nrecord=unread\n".to_string(),
            ),
            (
                CacheStatus {
                    operation: Some(CacheVerb::Install),
                    last: Some((CacheVerb::Remove, None)),
                    record: CacheRecord::Current(record.clone()),
                },
                format!("ok\noperation=install\nlast=remove\tok\nrecord=current\n{record}"),
            ),
            (
                CacheStatus {
                    operation: None,
                    last: Some((CacheVerb::Update, Some("no route".into()))),
                    record: CacheRecord::Older(record.clone()),
                },
                format!(
                    "ok\noperation=none\nlast=update\tfailed\tno route\nrecord=older\n{record}"
                ),
            ),
            (
                CacheStatus {
                    operation: None,
                    last: None,
                    record: CacheRecord::Failed,
                },
                "ok\noperation=none\nlast=none\nrecord=failed\n".to_string(),
            ),
        ] {
            assert_eq!(cache_answer("firefox", CacheAnswer::Status(status)), body);
        }
    }

    #[test]
    fn an_application_request_reaches_root_through_the_authority_worker() {
        let (runtime, _cleanup) = session(SurfaceKey {
            client: 1,
            object: 3,
        });
        let (launcher, queued) = crate::authority::Queued::launcher();
        let worker = thread::spawn(move || {
            let (verb, name, reply) = queued.cache(Duration::from_secs(5)).unwrap();
            assert_eq!((verb, name.as_str()), (CacheVerb::Remove, "firefox"));
            reply.send(CacheAnswer::Started).unwrap();
            queued
        });
        let deadline = Instant::now() + IO_TIMEOUT;
        let request = Request::parse("remove firefox").unwrap();
        assert_eq!(
            application_answer(&runtime, &launcher, request, deadline),
            "ok\n"
        );
        let queued = worker.join().unwrap();
        // Unanswered, it times out within the conversation's bound.
        let begin = Instant::now();
        let request = Request::parse("status firefox").unwrap();
        let soon = Instant::now() + Duration::from_millis(700);
        assert_eq!(
            application_answer(&runtime, &launcher, request, soon),
            "unavailable the program authority did not answer in time\n"
        );
        assert!(begin.elapsed() < Duration::from_secs(2));
        drop(queued);
    }

    #[test]
    fn clients_reserve_mutation_receipts_before_connecting() {
        let dir = crate::temp_dir::TempDir::new_in(Path::new("/tmp"), "td-ctl-budget").unwrap();
        let socket = dir.join("control");
        let release = Request::Clipboard {
            session: u128::MAX,
            hold: u64::MAX,
            action: ClipboardAction::Release,
        };
        let receipt = format!(
            "ok\ntd-clipboard-v1 session={:032x} hold={} window=@{} state=released\n",
            u128::MAX,
            u64::MAX,
            u64::MAX
        );
        for (request, reply) in [(Request::Fullscreen, "ok\n"), (release, &receipt)] {
            assert_eq!(
                ask_in(&crate::allocation::Alloc::new(0), &socket, request),
                Err(ControlFailure::OutOfMemory)
            );
            let listener = UnixListener::bind(&socket).unwrap();
            std::thread::scope(|scope| {
                let wire = format!("{request}\n");
                scope.spawn(move || {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut got = vec![0; wire.len()];
                    stream.read_exact(&mut got).unwrap();
                    assert_eq!(got, wire.as_bytes());
                    stream.write_all(reply.as_bytes()).unwrap();
                });
                assert_eq!(
                    ask_in(&crate::allocation::Alloc::new(1), &socket, request).unwrap(),
                    reply.strip_prefix("ok\n").unwrap()
                );
            });
            std::fs::remove_file(&socket).unwrap();
        }
    }

    #[test]
    fn grant_wires_and_answers_use_the_request_allowance() {
        let policy = crate::allocation::Alloc::new(0);
        assert_eq!(
            Request::parse_in(&policy, "network sandbox default host extra").unwrap_err(),
            ""
        );
        assert_eq!(
            decode_grant_answer_in(
                &policy,
                b"ok\nnetwork\thost\nro\tPictures\n".to_vec(),
                GrantKind::Sandbox,
                GrantVerb::List
            )
            .unwrap(),
            "network\thost\nro\tPictures\n"
        );
        let (runtime, _cleanup) = session(SurfaceKey {
            client: 1,
            object: 3,
        });
        let (launcher, queued) = crate::authority::Queued::launcher();
        for line in ["layout extra\n", "grant application firefox ro Pictures\n"] {
            let (server, mut client) = UnixStream::pair().unwrap();
            client.write_all(line.as_bytes()).unwrap();
            converse(&policy, server, &runtime, None, false, Some(&launcher)).unwrap();
            let mut body = String::new();
            client.read_to_string(&mut body).unwrap();
            assert_eq!(body, "unavailable out of memory\n");
        }
        assert!(queued.grants(Duration::ZERO).is_none());
        let full = format!(
            "grant application {} rw {}",
            "a".repeat(64),
            "x".repeat(GRANT_PATH_BYTES)
        );
        let request = Request::parse(&full).unwrap();
        let mut storage = [0; GRANT_REQUEST_LIMIT];
        assert_eq!(
            crate::allocation::format_into(&mut storage, format_args!("{request}\n")).unwrap(),
            format!("{full}\n")
        );
        let grant = Request::parse("grant application firefox ro My Pictures").unwrap();
        for limit in 0..2 {
            assert!(grant
                .grant_request_in(&crate::allocation::Alloc::new(limit))
                .is_err());
        }
        let owned = grant
            .grant_request_in(&crate::allocation::Alloc::new(2))
            .unwrap()
            .unwrap();
        assert_eq!(
            (owned.name.as_str(), owned.path.as_str()),
            ("firefox", "My Pictures")
        );
        let policy = crate::allocation::Alloc::new(0);
        assert_eq!(Request::parse_in(&policy, "layout extra").unwrap_err(), "");
        assert_eq!(
            Request::parse_in(&crate::allocation::Alloc::new(1), "layout extra").unwrap_err(),
            "'layout' takes no argument 'extra'"
        );
        assert_eq!(
            decode_grant_answer_in(
                &crate::allocation::Alloc::new(1),
                b"ok\nro\tPictures\r\n".to_vec(),
                GrantKind::Application,
                GrantVerb::List
            )
            .unwrap(),
            "ro\tPictures?\n"
        );
        let listing = "ok\nro\tMy\u{202e} Pictures\r\n";
        assert_eq!(
            decode_grant_answer_in(
                &policy,
                listing.as_bytes().to_vec(),
                GrantKind::Application,
                GrantVerb::List
            ),
            Err(ControlFailure::OutOfMemory)
        );
        assert_eq!(
            decode_grant_answer_in(
                &crate::allocation::Alloc::new(1),
                listing.as_bytes().to_vec(),
                GrantKind::Application,
                GrantVerb::List
            )
            .unwrap(),
            "ro\tMy? Pictures?\n"
        );
        assert_eq!(
            decode_grant_answer_in(
                &policy,
                b"ok\nrevoked\n".to_vec(),
                GrantKind::Sandbox,
                GrantVerb::Revoke
            )
            .unwrap(),
            "revoked\n"
        );
    }

    /// A grant names the application or sandbox kind, its name, the
    /// access and the directory as the rest of the line; anything short of
    /// that, a workspace or another kind or a directory past the table's
    /// bound is refused here.
    #[test]
    fn grant_requests_parse_whole_and_refuse_other_kinds() {
        let wire = Request::parse("network sandbox default host")
            .unwrap()
            .render();
        assert_eq!(wire, "network sandbox default host");
        let parsed = Request::parse("grant application firefox ro My Pictures/2026").unwrap();
        let Request::Grant {
            kind,
            name,
            access,
            path,
        } = parsed
        else {
            panic!("{parsed:?}");
        };
        assert_eq!(
            (kind, name.as_str(), access, path.as_str()),
            (
                GrantKind::Application,
                "firefox",
                GrantAccess::ReadOnly,
                "My Pictures/2026"
            )
        );
        assert_eq!(
            Request::parse("revoke application firefox My Pictures")
                .unwrap()
                .grant_request(),
            Some(GrantRequest {
                verb: GrantVerb::Revoke,
                kind: GrantKind::Application,
                name: "firefox".into(),
                path: "My Pictures".into(),
            })
        );
        assert_eq!(
            Request::parse("grants application web")
                .unwrap()
                .grant_request(),
            Some(GrantRequest {
                verb: GrantVerb::List,
                kind: GrantKind::Application,
                name: "web".into(),
                path: String::new(),
            })
        );
        // A sandbox takes the same three verbs, and its network.
        for (line, verb, path) in [
            ("grants sandbox default", GrantVerb::List, ""),
            (
                "grant sandbox default rw src/td",
                GrantVerb::Grant(GrantAccess::ReadWrite),
                "src/td",
            ),
            ("revoke sandbox default src/td", GrantVerb::Revoke, "src/td"),
            (
                "network sandbox default host",
                GrantVerb::Network(GrantNetwork::Host),
                "",
            ),
            (
                "network sandbox default off",
                GrantVerb::Network(GrantNetwork::Off),
                "",
            ),
        ] {
            assert_eq!(
                Request::parse(line).unwrap().grant_request(),
                Some(GrantRequest {
                    verb,
                    kind: GrantKind::Sandbox,
                    name: "default".into(),
                    path: path.into(),
                }),
                "{line}"
            );
        }
        let longest = "a".repeat(GRANT_PATH_BYTES);
        assert!(Request::parse(&format!("grant application firefox rw {longest}")).is_ok());
        for (line, expected) in [
            ("grant", "'grant' needs an account kind"),
            ("revoke", "'revoke' needs an account kind"),
            ("grant application", "'grant' needs an application name"),
            ("grant application firefox", "'grant' needs ro or rw"),
            (
                "grant application firefox rx Pictures",
                "'grant' needs ro or rw",
            ),
            ("grant application firefox ro", "a grant needs a directory"),
            ("grant application firefox ro ", "a grant needs a directory"),
            ("revoke application firefox", "a grant needs a directory"),
            ("grant application Firefox ro Pictures", "'Firefox' is not"),
            ("grant sandbox", "'grant' needs a sandbox name"),
            ("grants sandbox Default", "'Default' is not a sandbox name"),
            (
                "grant workspace agent-1 ro src",
                "workspace accounts take no grants",
            ),
            (
                "revoke workspace agent-1 src",
                "workspace accounts take no grants",
            ),
            (
                "grants workspace agent-1",
                "workspace accounts take no grants",
            ),
            ("grants service firefox", "'service' is not an account kind"),
            ("grants", "'grants' needs an account kind"),
            (
                "grants application firefox extra",
                "takes no argument 'extra'",
            ),
            // Only a sandbox's network is set here.
            (
                "network application firefox host",
                "an application's network is its declaration's",
            ),
            (
                "network workspace agent-1 host",
                "workspace accounts take no grants",
            ),
            ("network", "'network' needs an account kind"),
            ("network sandbox", "'network' needs a sandbox name"),
            ("network sandbox default", "'network' needs off or host"),
            ("network sandbox default on", "'network' needs off or host"),
            (
                "network sandbox default host extra",
                "takes no argument 'extra'",
            ),
        ] {
            let error = Request::parse(line).unwrap_err();
            assert!(error.contains(expected), "{line:?}: {error}");
        }
        assert!(
            Request::parse(&format!("grant application firefox rw {longest}a"))
                .unwrap_err()
                .contains("1024")
        );
        // A grant line fits its bound, and only a grant's line takes it.
        let line = format!("grant application {} rw {longest}", "a".repeat(64));
        assert!(line.len() <= GRANT_REQUEST_LIMIT);
        assert_eq!(request_limit(line.as_bytes()), GRANT_REQUEST_LIMIT);
        assert_eq!(request_limit(b"revoke application"), GRANT_REQUEST_LIMIT);
        for other in [&b"grants application"[..], b"layout", b"grantx", b"x"] {
            assert_eq!(request_limit(other), REQUEST_LIMIT);
        }
        // A control character in the directory is refused, not cut: a
        // newline would otherwise end the line at `Pictures`.
        for line in [
            "grant application firefox ro Pictures\nx",
            "grant application firefox ro Pic\ttures",
            "revoke application firefox Pictures\u{85}",
            "grant application firefox ro Pictures\r",
        ] {
            let error = Request::parse(line).unwrap_err();
            assert!(error.contains("control character"), "{line:?}: {error}");
        }
    }

    #[test]
    fn grant_answers_carry_rows_one_word_or_the_writers_reason() {
        let rows = || {
            vec![
                (GrantAccess::ReadOnly, "My Pictures".to_string()),
                (GrantAccess::ReadWrite, "Downloads".to_string()),
            ]
        };
        assert_eq!(
            grant_answer(GrantAnswer::Listed {
                network: None,
                rows: Vec::new()
            }),
            "ok\n"
        );
        assert_eq!(
            grant_answer(GrantAnswer::Listed {
                network: None,
                rows: rows()
            }),
            "ok\nro\tMy Pictures\nrw\tDownloads\n"
        );
        // A sandbox's listing begins with its network.
        assert_eq!(
            grant_answer(GrantAnswer::Listed {
                network: Some(GrantNetwork::Host),
                rows: rows()
            }),
            "ok\nnetwork\thost\nro\tMy Pictures\nrw\tDownloads\n"
        );
        assert_eq!(
            grant_answer(GrantAnswer::Listed {
                network: Some(GrantNetwork::Off),
                rows: Vec::new()
            }),
            "ok\nnetwork\toff\n"
        );
        for (outcome, word) in [
            (GrantOutcome::Added, "added"),
            (GrantOutcome::Changed, "changed"),
            (GrantOutcome::Unchanged, "unchanged"),
            (GrantOutcome::Revoked, "revoked"),
        ] {
            assert_eq!(
                grant_answer(GrantAnswer::Done(outcome)),
                format!("ok\n{word}\n")
            );
        }
        assert_eq!(
            grant_answer(GrantAnswer::Refused("~/Pictures does not exist".into())),
            "error ~/Pictures does not exist\n"
        );
        for answer in [
            GrantAnswer::Unstarted,
            GrantAnswer::Moved,
            GrantAnswer::Unfinished,
        ] {
            assert!(grant_answer(answer).starts_with("unavailable "));
        }
        assert!(grant_answer(GrantAnswer::Live).starts_with("error "));
        // td-ctl reads exactly those shapes back.
        let application = GrantKind::Application;
        let sandbox = GrantKind::Sandbox;
        assert_eq!(
            decode_grant_answer(
                b"ok\nro\tMy Pictures\nrw\tDownloads\n",
                application,
                GrantVerb::List
            )
            .unwrap(),
            "ro\tMy Pictures\nrw\tDownloads\n"
        );
        assert_eq!(
            decode_grant_answer(b"ok\n", application, GrantVerb::List).unwrap(),
            ""
        );
        assert_eq!(
            decode_grant_answer(b"ok\nnetwork\thost\nrw\tsrc\n", sandbox, GrantVerb::List).unwrap(),
            "network\thost\nrw\tsrc\n"
        );
        assert_eq!(
            decode_grant_answer(b"ok\nnetwork\toff\n", sandbox, GrantVerb::List).unwrap(),
            "network\toff\n"
        );
        // An inert row root wrote can hold what reorders or hides text;
        // td-ctl shows each such character as `?`, as td-software does.
        assert_eq!(
            decode_grant_answer(
                "ok\nro\tMusic/\u{202E}x\u{2028}\u{200B}\u{2066}\u{FEFF}\u{061C}\u{85}é\nrw\tDownloads\n"
                    .as_bytes(),
                application,
                GrantVerb::List
            )
            .unwrap(),
            "ro\tMusic/?x??????é\nrw\tDownloads\n"
        );
        assert_eq!(
            decode_grant_answer(
                b"ok\nadded\n",
                application,
                GrantVerb::Grant(GrantAccess::ReadOnly)
            )
            .unwrap(),
            "added\n"
        );
        assert_eq!(
            decode_grant_answer(b"ok\nrevoked\n", application, GrantVerb::Revoke).unwrap(),
            "revoked\n"
        );
        for word in ["changed\n", "unchanged\n"] {
            assert_eq!(
                decode_grant_answer(
                    format!("ok\n{word}").as_bytes(),
                    sandbox,
                    GrantVerb::Network(GrantNetwork::Host)
                )
                .unwrap(),
                word
            );
        }
        assert!(matches!(
            decode_grant_answer(b"error ~/x does not exist\n", application, GrantVerb::Revoke),
            Err(ControlFailure::Refused(reason)) if reason == "~/x does not exist"
        ));
        let host = GrantVerb::Network(GrantNetwork::Host);
        for (answer, kind, verb) in [
            (&b"ok\nrx\tPictures\n"[..], application, GrantVerb::List),
            (b"ok\nro\t\n", application, GrantVerb::List),
            (b"ok\nro\tPictures", application, GrantVerb::List),
            (
                b"ok\nrevoked\n",
                application,
                GrantVerb::Grant(GrantAccess::ReadWrite),
            ),
            (b"ok\nadded\n", application, GrantVerb::Revoke),
            (b"ok\n", application, GrantVerb::Revoke),
            (b"ok", application, GrantVerb::List),
            // A network line only a sandbox's listing has, and has first.
            (b"ok\nnetwork\thost\n", application, GrantVerb::List),
            (b"ok\n", sandbox, GrantVerb::List),
            (b"ok\nrw\tsrc\n", sandbox, GrantVerb::List),
            (b"ok\nrw\tsrc\nnetwork\thost\n", sandbox, GrantVerb::List),
            (b"ok\nnetwork\ton\n", sandbox, GrantVerb::List),
            (
                b"ok\nnetwork\toff\nnetwork\thost\n",
                sandbox,
                GrantVerb::List,
            ),
            (b"ok\nadded\n", sandbox, host),
            (b"ok\nrevoked\n", sandbox, host),
            (b"ok\n", sandbox, host),
        ] {
            assert!(
                matches!(
                    decode_grant_answer(answer, kind, verb),
                    Err(ControlFailure::Unreachable(_))
                ),
                "{answer:?}"
            );
        }
    }

    /// A grant request reaches root through the authority worker's control
    /// queue, beside the runtime; with no authority it is refused as every
    /// application request is.
    #[test]
    fn a_grant_request_reaches_root_through_the_authority_worker() {
        let (runtime, _cleanup) = session(SurfaceKey {
            client: 1,
            object: 3,
        });
        let (launcher, queued) = crate::authority::Queued::launcher();
        let worker = thread::spawn(move || {
            let (request, reply) = queued.grants(Duration::from_secs(5)).unwrap();
            assert_eq!(
                request,
                GrantRequest {
                    verb: GrantVerb::Grant(GrantAccess::ReadOnly),
                    kind: GrantKind::Application,
                    name: "firefox".into(),
                    path: "My Pictures".into(),
                }
            );
            reply.send(GrantAnswer::Done(GrantOutcome::Added)).unwrap();
            queued
        });
        let deadline = Instant::now() + IO_TIMEOUT;
        let request = Request::parse("grant application firefox ro My Pictures").unwrap();
        assert_eq!(
            application_answer(&runtime, &launcher, request, deadline),
            "ok\nadded\n"
        );
        let queued = worker.join().unwrap();
        let begin = Instant::now();
        let request = Request::parse("grants application firefox").unwrap();
        let soon = Instant::now() + Duration::from_millis(700);
        assert_eq!(
            application_answer(&runtime, &launcher, request, soon),
            "unavailable the program authority did not answer in time\n"
        );
        assert!(begin.elapsed() < Duration::from_secs(2));
        drop(queued);
        let mut runtime = runtime.lock().unwrap();
        for line in [
            "grants application firefox",
            "grant application firefox rw Pictures",
            "revoke application firefox Pictures",
            "grants sandbox default",
            "network sandbox default host",
        ] {
            let request = Request::parse(line).unwrap();
            assert!(matches!(
                apply(&mut runtime, request),
                Ok(Answer::ApplicationsDisabled)
            ));
        }
    }

    #[test]
    fn a_client_reads_a_status_body_and_nothing_else() {
        let body = "operation=none\nlast=none\nrecord=unread\n";
        assert_eq!(
            decode_application_status(format!("ok\n{body}").as_bytes()).unwrap(),
            body
        );
        assert!(matches!(
            decode_application_status(b"error an operation on firefox is already running\n"),
            Err(ControlFailure::Refused(_))
        ));
        for bad in [
            &b"ok\n"[..],
            b"ok\noperation=none",
            b"ok\nworkspace 1\n",
            b"ok\noperation=\xff\n",
        ] {
            assert!(matches!(
                decode_application_status(bad),
                Err(ControlFailure::Unreachable(_))
            ));
        }
    }

    #[test]
    fn a_launch_the_worker_cannot_take_is_unavailable() {
        let (runtime, _cleanup) = session(SurfaceKey {
            client: 1,
            object: 3,
        });
        let (launcher, _queued) = crate::authority::Queued::launcher();
        let installed = crate::authority::Installed::default();
        {
            let mut runtime = runtime.lock().unwrap();
            runtime.set_launcher_table(crate::launcher_table::tests::image());
            runtime.set_installed(installed.clone());
        }
        installed.answer(b"\x88\x01\x01\x07firefox").unwrap();
        // A terminal launch holds the worker's one slot.
        assert!(launcher.launch().is_ok());
        let launch = Request::parse("launch firefox").unwrap();
        let answer = application_answer(&runtime, &launcher, launch, Instant::now() + IO_TIMEOUT);
        assert!(answer.starts_with("unavailable "), "{answer}");
    }

    #[test]
    fn launch_raises_or_starts_a_table_application_by_name() {
        let (runtime, _cleanup) = session(SurfaceKey {
            client: 1,
            object: 3,
        });
        let (launcher, queued) = crate::authority::Queued::launcher();
        let deadline = Instant::now() + IO_TIMEOUT;
        let launch = Request::parse("launch firefox").unwrap();
        assert_eq!(
            application_answer(&runtime, &launcher, launch, deadline),
            "error firefox has no launcher entry\n"
        );
        assert_eq!(queued.supervised(), None);
        let installed = crate::authority::Installed::default();
        {
            let mut runtime = runtime.lock().unwrap();
            runtime.set_launcher_table(crate::launcher_table::tests::image());
            runtime.set_installed(installed.clone());
        }
        // Before root's first answer the card shows no application.
        let launch = Request::parse("launch mail").unwrap();
        assert_eq!(
            application_answer(&runtime, &launcher, launch, deadline),
            "unavailable root has not said whether mail is installed; ask again shortly\n"
        );
        assert_eq!(queued.supervised(), None);
        // A launch never installs: Firefox, not installed, is refused and
        // nothing is asked of root; mail, which the image ships, starts.
        installed.answer(b"\x88\x01\x00\x07firefox").unwrap();
        installed.take_due();
        let launch = Request::parse("launch firefox").unwrap();
        assert_eq!(
            application_answer(&runtime, &launcher, launch, deadline),
            "error firefox is not installed; install it in td-software\n"
        );
        assert_eq!(queued.supervised(), None);
        // A refusal asks root again, in case the set is stale.
        assert!(installed.take_due());
        let launch = Request::parse("launch mail").unwrap();
        assert!(matches!(
            application_answer_in(&Alloc::new(0), &runtime, &launcher, launch, deadline),
            Err(allocation::FormatError::Allocation)
        ));
        assert_eq!(queued.supervised(), None);
        assert_eq!(
            application_answer_in(&Alloc::new(1), &runtime, &launcher, launch, deadline).unwrap(),
            "ok\n"
        );
        assert_eq!(
            queued.supervised(),
            Some(crate::authority::Supervised::Start("mail".into()))
        );
        // Settling right after an install, its row is not yet a refusal.
        installed.answer(b"\x88\x01\x02\x07firefox").unwrap();
        let launch = Request::parse("launch firefox").unwrap();
        assert_eq!(
            application_answer(&runtime, &launcher, launch, deadline),
            "unavailable root has not said whether firefox is installed; ask again shortly\n"
        );
        assert_eq!(queued.supervised(), None);
        assert!(installed.take_due());
        // Installed, Firefox starts as the card's entry does, asking nothing.
        installed.answer(b"\x88\x01\x01\x07firefox").unwrap();
        let launch = Request::parse("launch firefox").unwrap();
        assert_eq!(
            application_answer(&runtime, &launcher, launch, deadline),
            "ok\n"
        );
        assert!(!installed.take_due());
        assert_eq!(
            queued.supervised(),
            Some(crate::authority::Supervised::Start("firefox".into()))
        );
        let other = Request::parse("launch other").unwrap();
        assert_eq!(
            application_answer(&runtime, &launcher, other, deadline),
            "error other has no launcher entry\n"
        );
        {
            let mut runtime = runtime.lock().unwrap();
            runtime.enable_attention(true);
            runtime.lock_session(&crate::input::test_origin()).unwrap();
        }
        assert_eq!(
            application_answer(&runtime, &launcher, launch, deadline),
            "error the session is locked\n"
        );
        assert_eq!(queued.supervised(), None);
    }

    #[test]
    fn job_notices_wait_for_the_bar_and_clear_only_their_own_failure() {
        let dir = crate::temp_dir::TempDir::new("job-notice").unwrap();
        let fb =
            crate::framebuffer::Framebuffer::test_file(&dir.join("fb"), 800, 600, 3200).unwrap();
        let runtime = Mutex::new(Runtime::new(fb));
        for line in [
            "job-failed",
            "job-failed ../x",
            "job-failed foo reason",
            "job-clear .hidden",
        ] {
            assert!(answer(&runtime, line).starts_with("error "), "{line}");
        }
        assert_eq!(answer(&runtime, "job-failed mail-backup"), "ok\n");
        assert_eq!(answer(&runtime, "job-failed mail-backup"), "ok\n");
        assert!(answer(&runtime, "job-failed other").starts_with("unavailable "));
        assert_eq!(answer(&runtime, "job-clear other"), "ok\n");
        assert_eq!(
            runtime.lock().unwrap().take_notice().as_deref(),
            Some("Job failed: mail-backup")
        );
        assert_eq!(answer(&runtime, "job-failed other"), "ok\n");
        assert_eq!(answer(&runtime, "job-clear other"), "ok\n");
        assert!(!runtime.lock().unwrap().has_notice());
        runtime
            .lock()
            .unwrap()
            .input_notice("KEYBOARD ADDED")
            .unwrap();
        assert_eq!(answer(&runtime, "job-clear other"), "ok\n");
        assert!(answer(&runtime, "job-failed other").starts_with("unavailable "));
        assert_eq!(
            runtime.lock().unwrap().take_notice().as_deref(),
            Some("KEYBOARD ADDED")
        );
        {
            let mut rt = runtime.lock().unwrap();
            rt.enable_attention(true);
            rt.lock_session(&crate::input::test_origin()).unwrap();
        }
        assert!(answer(&runtime, "job-failed other").starts_with("unavailable "));
        assert!(!runtime.lock().unwrap().has_notice());
    }

    #[test]
    fn lock_state_reports_the_lock_surface_and_nothing_else() {
        let (runtime, _cleanup) = session(SurfaceKey {
            client: 1,
            object: 3,
        });
        let state = |runtime: &Arc<Mutex<Runtime>>| match apply(
            &mut runtime.lock().unwrap(),
            Request::LockState,
        )
        .unwrap()
        {
            Answer::Report(report) => report,
            _ => panic!("lock-state answers a report"),
        };
        assert_eq!(Request::parse("lock-state").unwrap(), Request::LockState);
        assert_eq!(state(&runtime), "unlocked\n");
        {
            let mut runtime = runtime.lock().unwrap();
            runtime.enable_attention(true);
            runtime.lock_session(&crate::input::test_origin()).unwrap();
        }
        assert_eq!(state(&runtime), "locked\n");
        assert_eq!(
            decode_lock_state(b"ok\nunlocked\n").ok(),
            Some("unlocked\n")
        );
        assert!(decode_lock_state(b"ok\nunlocked\nlocked\n").is_err());
        assert!(decode_lock_state(b"ok\n").is_err());
        assert!(decode_lock_state(b"error no such request 'lock-state'; try 'help'\n").is_err());
    }

    /// Outside the paired profile no suspend is watched, so the count is
    /// none of either; the reply is two decimal counts and nothing else.
    #[test]
    fn resume_state_reports_two_counts() {
        let (runtime, _cleanup) = session(SurfaceKey {
            client: 1,
            object: 3,
        });
        assert_eq!(
            Request::parse("resume-state").unwrap(),
            Request::ResumeState
        );
        match apply(&mut runtime.lock().unwrap(), Request::ResumeState).unwrap() {
            Answer::Report(report) => assert_eq!(report, "resumes 0 frames 0\n"),
            _ => panic!("resume-state answers a report"),
        }
        assert_eq!(
            decode_resume_state(b"ok\nresumes 1 frames 0\n").ok(),
            Some("resumes 1 frames 0\n")
        );
        for bad in [
            &b"ok\nresumes 1 frames 0"[..],
            b"ok\nresumes 1 frames\n",
            b"ok\nresumes -1 frames 0\n",
            b"ok\nresumes 1 frames 0 extra\n",
            b"ok\nresumes  1 frames 0\n",
            b"ok\nresumes 01 frames 0\n",
            b"ok\nresumes 1 frames 00\n",
            b"ok\n",
            b"ok\nresumes 1 frames 0\n\n",
            b"ok\nresumes 18446744073709551616 frames 0\n",
        ] {
            assert!(
                matches!(
                    decode_resume_state(bad),
                    Err(ControlFailure::Unreachable(_))
                ),
                "{bad:?}"
            );
        }
        assert!(decode_resume_state(b"ok\nresumes 18446744073709551615 frames 0\n").is_ok());
        assert!(matches!(
            decode_resume_state(b"error no such request 'resume-state'; try 'help'\n"),
            Err(ControlFailure::Refused(_))
        ));
        // Over the socket: the line td-ctl writes and the body it keeps.
        let dir = crate::temp_dir::TempDir::new_in(Path::new("/tmp"), "td-ctl-resume").unwrap();
        let socket = dir.join("control");
        let listener = UnixListener::bind(&socket).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut got = vec![0; b"resume-state\n".len()];
                stream.read_exact(&mut got).unwrap();
                assert_eq!(got, b"resume-state\n");
                stream.write_all(b"ok\nresumes 2 frames 0\n").unwrap();
            });
            assert_eq!(
                ask_in(
                    &crate::allocation::Alloc::UNLIMITED,
                    &socket,
                    Request::ResumeState
                )
                .unwrap(),
                "resumes 2 frames 0\n"
            );
        });
        // A refused reply allocation answers the fixed out-of-memory line.
        runtime.lock().unwrap().admission = crate::allocation::Alloc::new(0);
        let (server, mut client) = UnixStream::pair().unwrap();
        client.write_all(b"resume-state\n").unwrap();
        let policy = crate::allocation::Alloc::UNLIMITED;
        converse(&policy, server, &runtime, None, false, None).unwrap();
        let mut body = String::new();
        client.read_to_string(&mut body).unwrap();
        assert_eq!(body, "unavailable out of memory\n");
    }

    /// The `dmabuf` report says, per window, whether its own surface shows
    /// a client dmabuf and, once a copy has landed, that copy's middle
    /// pixel; a copy's surface and a dmabuf with no copy say `none`.
    #[test]
    fn the_dmabuf_report_samples_each_windows_landed_copy() {
        let (runtime, _cleanup) = session(SurfaceKey {
            client: 1,
            object: 3,
        });
        let dmabuf = SurfaceKey {
            client: 2,
            object: 3,
        };
        let report = |runtime: &Arc<Mutex<Runtime>>| match apply(
            &mut runtime.lock().unwrap(),
            Request::Dmabuf,
        )
        .unwrap()
        {
            Answer::Report(report) => report,
            _ => panic!("dmabuf answers a report"),
        };
        assert_eq!(Request::parse("dmabuf").unwrap(), Request::Dmabuf);
        // Outside the dmabuf test boot the verb is refused as one the
        // compositor does not know, over the socket too: a window's
        // content is not the control channel's to tell.
        assert!(matches!(
            apply(&mut runtime.lock().unwrap(), Request::Dmabuf),
            Ok(Answer::NoSuchRequest(DMABUF_UNKNOWN))
        ));
        let refused = temporary("control-dmabuf-refused");
        serve(
            &refused.0,
            Arc::clone(&runtime),
            SocketPolicy::Private,
            None,
        )
        .expect("serve");
        match ask(&refused.0, Request::Dmabuf) {
            Err(ControlFailure::Refused(why)) => {
                assert_eq!(why, "no such request 'dmabuf'; try 'help'")
            }
            other => panic!("dmabuf outside the test boot answered {other:?}"),
        }
        runtime.lock().unwrap().set_dmabuf_test_mode(true);
        runtime
            .lock()
            .unwrap()
            .commit(dmabuf, crate::buffer::Surface::dmabuf_for_test(4, 4, 64))
            .unwrap();
        let answered = report(&runtime);
        let mut lines = answered.lines();
        assert_eq!(lines.next(), Some("dmabuf windows=2"));
        let records: Vec<&str> = lines.collect();
        assert_eq!(records.len(), 2, "{answered}");
        assert!(records
            .iter()
            .all(|line| line.starts_with("dmabuf-window id=@")));
        assert!(
            records
                .iter()
                .any(|line| line.ends_with(" held=0 expiries=0 shows=other pixel=none app_id=")),
            "{answered}"
        );
        assert!(
            records
                .iter()
                .any(|line| line.ends_with(" held=0 expiries=0 shows=dmabuf pixel=none app_id=")),
            "{answered}"
        );
        // A landed copy: the middle pixel of 4 by 4 is the eleventh, its
        // bytes blue, green, red, then the fourth.
        let mut pixels = vec![0u8; 64];
        pixels[40..44].copy_from_slice(&[0x33, 0x22, 0x11, 0xff]);
        let buffer = Arc::new(crate::buffer::DmabufBuffer::for_test(4, 4, 64));
        runtime
            .lock()
            .unwrap()
            .commit(
                dmabuf,
                crate::buffer::Surface::dmabuf_of(buffer, None, Some(pixels)),
            )
            .unwrap();
        let answered = report(&runtime);
        assert!(
            answered.contains(" shows=dmabuf pixel=112233 app_id=\n"),
            "{answered}"
        );
        // td-ctl's own round trip: the body as the compositor wrote it.
        let socket = temporary("control-dmabuf");
        serve(&socket.0, Arc::clone(&runtime), SocketPolicy::Private, None).expect("serve");
        assert_eq!(ask(&socket.0, Request::Dmabuf).expect("dmabuf"), answered);
        // What td-ctl refuses: a count its records do not meet, a foreign
        // record, a cut record, and the compositor's refusal.
        assert_eq!(
            decode_dmabuf_report(b"ok\ndmabuf windows=0\n").ok(),
            Some("dmabuf windows=0\n")
        );
        for bad in [
            &b"ok\ndmabuf windows=1\n"[..],
            b"ok\ndmabuf windows=1\nwindow id=@1\n",
            b"ok\ndmabuf windows=1\ndmabuf-window id=@1",
            b"ok\nwindows=0\n",
            b"error no such request 'dmabuf'; try 'help'\n",
        ] {
            assert!(decode_dmabuf_report(bad).is_err(), "{bad:?}");
        }
        let admission = Alloc::UNLIMITED;
        assert_eq!(
            dmabuf_report_in(
                &admission,
                [DmabufWindow {
                    handle: 7,
                    held: 2,
                    expiries: 1,
                    dmabuf: true,
                    pixel: Some([0xab, 0, 0x0c]),
                    app_id: Some("td dmabuf\nprobe"),
                }]
                .into_iter()
            )
            .unwrap(),
            "dmabuf windows=1\n\
             dmabuf-window id=@7 held=2 expiries=1 shows=dmabuf pixel=ab000c \
             app_id=td_dmabuf_probe\n"
        );
    }
}
