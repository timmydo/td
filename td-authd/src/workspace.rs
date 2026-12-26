//! The workspace launch intake (td-authd/DESIGN.md, "Workspace launch
//! intake"): root's service at `WORKSPACE_INTAKE`, where the primary
//! human's programs create and delete sandboxes, list and change their
//! grants and network, and ask for a shell or a command in one; and create
//! and delete td-agent's workspace slots and start a workspace instance,
//! td-agent's jailed tool host, in one ("Workspace instances"). For a
//! launch root prepares the ledger account, publishes its grant views (a
//! sandbox's from the grant table, a workspace's from the launch's plan),
//! writes a root-owned spec, and starts td-jail's workspace kind as the
//! account, the accepted connection its channel.

use crate::application;
use crate::flathub_app;
use crate::grant_requests::{self, Failed, Written};
use crate::grant_views;
use crate::primary_account;
use crate::stderr_tail;
use crate::workload_accounts::{
    self as accounts, canonical_decimal, Kind, KVM_REQUEST_PREFIX, WORKSPACE_INTAKE,
    WORKSPACE_SPECS,
};
use crate::workload_grants::{self, Access, Directory, Network, Role};
use crate::{allocation, refused};
use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The longest request, its newline included: room for a `run` line's
/// encoded command and a grant's longest path.
const MAX_REQUEST: usize = 8192;
/// The longest workspace instance request, every line of its plan
/// included: its encoded arguments and its directories' paths.
const MAX_INSTANCE_REQUEST: usize = 64 * 1024;
/// A plan's most directories: what an account's manifest lists and
/// td-jail binds.
const MAX_PLAN: usize = workload_grants::MAX_DIRECTORIES;
/// The line that ends a plan.
const PLAN_END: &[u8] = b"end\n";
/// How a workspace instance's request begins.
const INSTANCE: &[u8] = b"workspace launch ";
/// How long a peer has to send its whole request.
const REQUEST_DEADLINE: Duration = Duration::from_secs(2);
/// The most launches at once, over every sandbox, each holding its thread
/// until its shell or command ends.
const MAX_LAUNCHES: usize = 16;
/// The most workspace instances at once, over every slot, and of one
/// slot: td-agent's file tools, each command's and each server's own,
/// each holding its thread until it ends. A pool of their own, so neither
/// sandboxes nor workspaces leave the other none.
const MAX_INSTANCES: usize = 128;
const MAX_SLOT_INSTANCES: usize = 32;
/// The connections served at once: the launches, the instances and room
/// for other verbs, each answered and gone, which neither fills.
const MAX_REQUESTS: usize = MAX_LAUNCHES + MAX_INSTANCES + 4;
/// A terminal type, as td-sandbox's relay admits one.
const MAX_TERM: usize = 64;
const MAX_REASON: usize = 200;
const MAX_PATH: usize = 4096;
/// A `run` command's most words, its program among them.
const MAX_ARGUMENTS: usize = 128;
/// The jail's entry, td-sandbox's `--inside` relay, and the shell `start`
/// runs: td's own, never one a caller names.
const ENTRY: &str = "/bin/td-sandbox";
const SHELL: &str = "/bin/sh";
/// A workspace instance's entry, td-agent, whose jailed tool host the
/// caller's arguments start, and the program td-jail binds beside it:
/// td's own, never ones a caller names.
const AGENT: &str = "/bin/td-agent";
const TXT: &str = "/bin/td-txt";
/// The unified cgroup hierarchy, where a workload's delegation lies.
const CGROUPS: &str = "/sys/fs/cgroup";
/// How long a deletion waits for the processes of the account's
/// delegation to end once killed, and how often it looks.
const STOP_DEADLINE: Duration = Duration::from_secs(10);
const STOP_POLL: Duration = Duration::from_millis(20);
/// The most of a delegation's `cgroup.events` read.
const MAX_EVENTS: u64 = 4096;
/// The answer to an admitted launch, after which the connection is the
/// jail's; a refusal is `refused`, a space and the reason.
const STARTED: &[u8] = b"ok\n";
/// Where everything after a launch's answer is reported, which
/// td-sandbox names when the connection ends before the relay begins.
const LOG: &str = "/var/log/svc/workspace-intake.log";
/// Linux x86-64's `O_NOFOLLOW` and `O_DIRECTORY`.
const O_NOFOLLOW: i32 = 0o400_000;
const O_DIRECTORY: i32 = 0o200_000;
/// And `O_PATH`, a handle that reads nothing.
const O_PATH: i32 = 0o10_000_000;
/// How deep a sandbox's home may nest for its account to empty it: one
/// open directory and one listing per level.
const EMPTY_DEPTH: usize = 128;
/// How often the account walks its home before the home must be empty.
const EMPTY_PASSES: usize = 4;
/// Root's mark in a deleted sandbox's emptied home: a root-owned file the
/// account, which runs only in a launch a mark refuses, never gets to.
const DELETED_MARK: &str = accounts::DELETED_MARK;
/// The refusals td-sandbox reads by their words: a creation over a
/// sandbox that holds files or grants, and a launch or grant change of a
/// deleted one.
const EXISTS: &str = "exists";
const DELETED: &str = "deleted";
/// Before a refusal asking again cannot change: the writer's or root's
/// validation refusing the request itself, its path, its account or the
/// table's bounds. Every other refusal, a claim's, a busy table's, a
/// failed writer's or a failed allocation's, may pass.
const FINAL: &str = "final: ";
/// Before a deletion's refusal that came before the account began to empty
/// its home: every file is there. td-agent believes only this word of it,
/// so what leaves it out, and an answer that never came, says files may be
/// gone.
const UNTOUCHED: &str = "no file deleted: ";
/// The first pause after a failed accept, doubled for each failure in a
/// row up to `ACCEPT_PAUSE_MAX`: a descriptor or memory shortage passes,
/// and leaving would end every shell the service launched.
const ACCEPT_PAUSE: Duration = Duration::from_millis(50);
const ACCEPT_PAUSE_MAX: Duration = Duration::from_secs(1);

/// Root's spec tree: where it lies, the directory below which every
/// directory on the way is made and checked, and the uid and gid that own
/// them all, root's on a running system. A test passes a scratch tree of
/// its own.
struct SpecTree<'a> {
    base: &'a Path,
    root: &'a Path,
    owner: (u32, u32),
}

/// The spec tree root keeps at `WORKSPACE_SPECS`.
fn specs() -> SpecTree<'static> {
    SpecTree {
        base: Path::new(RUN),
        root: Path::new(WORKSPACE_SPECS),
        owner: (0, 0),
    }
}

/// Where root's intakes and specs lie below.
const RUN: &str = "/run";

/// How a launch's relay meets its program: a fresh PTY, or pipes that keep
/// stderr apart and pass stdin's end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Pty,
    Pipes,
}

impl Mode {
    fn parse(word: &str) -> Option<Self> {
        match word {
            "pty" => Some(Self::Pty),
            "pipes" => Some(Self::Pipes),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Pty => "pty",
            Self::Pipes => "pipes",
        }
    }
}

/// A shell or a command in the sandbox, under the declared runtime
/// `runtime` or td's own trees, through a relay of `mode` on a terminal
/// of type `term`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Launch {
    pub(crate) mounts: crate::sandbox_layout::Layout,
    pub(crate) kvm: bool,
    pub(crate) personal_home_path: bool,
    pub(crate) runtime: Option<&'static str>,
    pub(crate) mode: Mode,
    pub(crate) term: String,
    /// The program and its arguments; none for the workspace shell.
    pub(crate) command: Option<Vec<String>>,
}

impl Launch {
    fn words(&self, admission: &dyn allocation::Reservations) -> Result<Vec<String>, String> {
        if let Some(command) = &self.command {
            return copied(admission, command);
        }
        if self
            .runtime
            .is_some_and(|runtime| runtime != flathub_app::NATIVE_GLIBC)
        {
            // The runtime's /bin/sh exists only after td-jail builds /bin.
            return copied(admission, &[SHELL, "-i"]);
        }
        let native = fs::canonicalize(SHELL)
            .map_err(|e| request_message(admission, format_args!("{SHELL}: {e}")))?;
        let shell = native.to_str().ok_or_else(|| {
            request_message(admission, format_args!("{} is not UTF-8", native.display()))
        })?;
        copied(admission, &[shell, "-i"])
    }
}

/// A workspace instance's td-jail profile: `development` shares the
/// host's network, `isolated` has its own with loopback alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Profile {
    Development,
    Isolated,
}

impl Profile {
    fn parse(word: &str) -> Option<Self> {
        match word {
            "development" => Some(Self::Development),
            "isolated" => Some(Self::Isolated),
            _ => None,
        }
    }
}

/// One directory of a workspace instance's plan: its role, and its path
/// relative to the human's home, admitted by
/// `workload_grants::validate_role`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) role: Role,
    pub(crate) path: String,
}

/// td-agent's jailed tool host in a workspace slot: td-jail's `profile`,
/// the declared runtime `runtime` or td's own trees, the entry's
/// `arguments`, and the plan of the human's directories it binds.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Instance {
    pub(crate) profile: Profile,
    pub(crate) runtime: Option<&'static str>,
    pub(crate) arguments: Vec<String>,
    pub(crate) plan: Vec<Entry>,
}

/// What a request asks of the sandbox or workspace slot it names.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verb {
    Launch(Launch),
    /// A workspace slot's instance.
    Instance(Instance),
    /// Its account, allocated when the ledger has none.
    Create,
    /// Its processes ended, its grant rows revoked and its home emptied;
    /// its ledger row stays.
    Delete,
    /// Whether the ledger holds it, and whether it holds files or grants.
    Status,
    /// Its directory rows and network listed, or one of them changed,
    /// through the grant table's writer.
    Grants(grant_requests::Verb),
}

/// One request: a verb and a sandbox or a workspace slot, by its kind and
/// ledger name.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Request {
    pub(crate) kind: Kind,
    pub(crate) name: String,
    pub(crate) verb: Verb,
}

fn request_limit(line: &[u8]) -> usize {
    if line.starts_with(INSTANCE) {
        MAX_INSTANCE_REQUEST
    } else if line.starts_with(KVM_REQUEST_PREFIX.as_bytes()) {
        MAX_REQUEST + KVM_REQUEST_PREFIX.len()
    } else {
        MAX_REQUEST
    }
}

impl Request {
    /// One line, single spaces, nothing else:
    ///
    /// - `start NAME RUNTIME TERM`, td's shell on a PTY;
    /// - `run NAME RUNTIME pty|pipes TERM WORD...`, a command, each word
    ///   `x` and its UTF-8 bytes in lowercase hex;
    /// - `create NAME`, `delete NAME` and `grants NAME`;
    /// - `grant NAME ro|rw PATH`, `revoke NAME PATH` and `network NAME
    ///   off|host`, PATH the rest of the line, relative to the human's home.
    ///
    /// NAME is a ledger name (td-sandbox's that begin with a digit or a
    /// hyphen are not), RUNTIME `native` or a declared runtime's td name,
    /// TERM a terminal type of td-sandbox's relay grammar.
    ///
    /// A workspace slot's verbs begin `workspace`: `workspace create
    /// SLOT`, `workspace delete SLOT`, `workspace status SLOT` and
    /// `workspace launch SLOT development|isolated RUNTIME WORD...`, the
    /// entry's arguments encoded as `run`'s are, a runtime only with
    /// `development`. SLOT is one of td-agent's slots
    /// (`workload_accounts::workspace_slot`). A launch's plan follows on
    /// lines of its own (`read_plan`).
    pub(crate) fn parse(
        admission: &dyn allocation::Reservations,
        line: &[u8],
    ) -> Result<Self, Cow<'static, str>> {
        if line.len() > request_limit(line) {
            return Err(Cow::Borrowed("the workspace request is too long"));
        }
        let text = std::str::from_utf8(line)
            .ok()
            .and_then(|text| text.strip_suffix('\n'))
            .filter(|text| !text.chars().any(char::is_control))
            .ok_or_else(|| Cow::Borrowed("the workspace request is not one line"))?;
        let malformed = || Cow::Borrowed("the workspace request is malformed");
        let (kvm, text) = match text.strip_prefix(KVM_REQUEST_PREFIX) {
            Some(launch) => (true, launch),
            None => (false, text),
        };
        let (verb, rest) = text.split_once(' ').ok_or_else(malformed)?;
        if kvm && !matches!(verb, "start" | "start-home" | "run" | "run-home") {
            return Err(malformed());
        }
        let named = |name: &str| {
            if accounts::valid_name(name) {
                allocation::string_in(admission, name).map_err(|_| Cow::Borrowed("out of memory"))
            } else {
                Err(Cow::Borrowed("the workspace request names no sandbox"))
            }
        };
        let path = |path: &str| {
            if !path.is_empty() && path.len() <= grant_requests::PATH_BYTES {
                allocation::copy_vec(admission, path.as_bytes())
                    .map_err(|_| Cow::Borrowed("out of memory"))
            } else {
                Err(Cow::Borrowed("the workspace request names no path"))
            }
        };
        let (name, verb) = match verb {
            "start" | "start-home" => {
                let [name, runtime, term] = words(rest).ok_or_else(malformed)?;
                let launch = Launch {
                    mounts: Default::default(),
                    kvm,
                    personal_home_path: verb.ends_with("-home"),
                    runtime: runtime_of(runtime)?,
                    mode: Mode::Pty,
                    term: term_of(admission, term)?,
                    command: None,
                };
                (name, Verb::Launch(launch))
            }
            "run" | "run-home" => {
                let mut words = rest.splitn(5, ' ');
                let (Some(name), Some(runtime), Some(mode), Some(term)) =
                    (words.next(), words.next(), words.next(), words.next())
                else {
                    return Err(malformed());
                };
                let launch = Launch {
                    mounts: Default::default(),
                    kvm,
                    personal_home_path: verb.ends_with("-home"),
                    runtime: runtime_of(runtime)?,
                    mode: Mode::parse(mode).ok_or_else(malformed)?,
                    term: term_of(admission, term)?,
                    command: Some(command_of(admission, words.next())?),
                };
                (name, Verb::Launch(launch))
            }
            "workspace" => return workspace_request(admission, rest),
            "create" | "delete" | "status" | "grants" => {
                let [name] = words(rest).ok_or_else(malformed)?;
                let verb = match verb {
                    "create" => Verb::Create,
                    "delete" => Verb::Delete,
                    "status" => Verb::Status,
                    _ => Verb::Grants(grant_requests::Verb::List { start: 0 }),
                };
                (name, verb)
            }
            "grant" => {
                let mut words = rest.splitn(3, ' ');
                let (Some(name), Some(access), Some(granted)) =
                    (words.next(), words.next(), words.next())
                else {
                    return Err(malformed());
                };
                let access = Access::parse(access).ok_or_else(malformed)?;
                (
                    name,
                    Verb::Grants(grant_requests::Verb::Grant(access, path(granted)?)),
                )
            }
            "revoke" => {
                let (name, revoked) = rest.split_once(' ').ok_or_else(malformed)?;
                (
                    name,
                    Verb::Grants(grant_requests::Verb::Revoke(path(revoked)?)),
                )
            }
            "network" => {
                let [name, network] = words(rest).ok_or_else(malformed)?;
                let network = Network::parse(network).ok_or_else(malformed)?;
                (name, Verb::Grants(grant_requests::Verb::Network(network)))
            }
            _ => return Err(malformed()),
        };
        Ok(Self {
            kind: Kind::Sandbox,
            name: named(name)?,
            verb,
        })
    }
}

/// The words of a command or an entry's arguments, each `x` and its
/// UTF-8 bytes in lowercase hex: at least one, the first not empty, and
/// at most `MAX_ARGUMENTS`.
fn command_of(
    admission: &dyn allocation::Reservations,
    encoded: Option<&str>,
) -> Result<Vec<String>, Cow<'static, str>> {
    let missing = || Cow::Borrowed("the workspace request names no command");
    let encoded = encoded.ok_or_else(missing)?;
    if encoded.split(' ').next() == Some("x")
        || encoded.split(' ').take(MAX_ARGUMENTS + 1).count() > MAX_ARGUMENTS
    {
        return Err(missing());
    }
    let mut command = Vec::new();
    for word in encoded.split(' ') {
        let Some(argument) = argument(admission, word)? else {
            return Err(Cow::Borrowed(
                "the workspace request's command is not encoded",
            ));
        };
        allocation::push_in(admission, &mut command, argument)
            .map_err(|_| Cow::Borrowed("out of memory"))?;
    }
    Ok(command)
}

/// A workspace slot's request after its `workspace` (`Request::parse`);
/// a launch's plan is read after it.
fn workspace_request(
    admission: &dyn allocation::Reservations,
    rest: &str,
) -> Result<Request, Cow<'static, str>> {
    let malformed = || Cow::Borrowed("the workspace request is malformed");
    let (verb, rest) = rest.split_once(' ').ok_or_else(malformed)?;
    let slot = |name: &str| {
        if accounts::workspace_slot(name).is_some() {
            allocation::string_in(admission, name).map_err(|_| Cow::Borrowed("out of memory"))
        } else {
            Err(Cow::Borrowed(
                "the workspace request names no workspace slot",
            ))
        }
    };
    let (name, verb) = match verb {
        "create" | "delete" | "status" => {
            let [name] = words(rest).ok_or_else(malformed)?;
            let verb = match verb {
                "create" => Verb::Create,
                "delete" => Verb::Delete,
                _ => Verb::Status,
            };
            (name, verb)
        }
        "launch" => {
            let mut words = rest.splitn(4, ' ');
            let (Some(name), Some(profile), Some(runtime)) =
                (words.next(), words.next(), words.next())
            else {
                return Err(malformed());
            };
            let profile = Profile::parse(profile).ok_or_else(malformed)?;
            let runtime = runtime_of(runtime)?;
            // td's glibc at /lib is a sandbox's choice; td-agent offers none.
            if runtime == Some(flathub_app::NATIVE_GLIBC) {
                return Err(Cow::Borrowed("native-glibc is a td-sandbox runtime"));
            }
            if runtime.is_some() && profile == Profile::Isolated {
                return Err(Cow::Borrowed(
                    "a workspace runtime runs only in a development instance",
                ));
            }
            let instance = Instance {
                profile,
                runtime,
                arguments: command_of(admission, words.next())?,
                plan: Vec::new(),
            };
            (name, Verb::Instance(instance))
        }
        _ => return Err(malformed()),
    };
    Ok(Request {
        kind: Kind::Workspace,
        name: slot(name)?,
        verb,
    })
}

/// One line of a workspace instance's plan, `ROLE PATH`, its newline
/// taken: a role td-jail binds and a path below the human's home, the
/// rest of the line, which `workload_grants::validate_role` admits in
/// that role. Its refusal is final: asking again cannot change it.
fn plan_entry(line: &[u8]) -> Result<(Role, &str), Cow<'static, str>> {
    let text = std::str::from_utf8(line)
        .ok()
        .and_then(|text| text.strip_suffix('\n'))
        .ok_or_else(|| Cow::Borrowed("the workspace plan's line is not one line"))?;
    let (role, path) = text
        .split_once(' ')
        .ok_or_else(|| Cow::Borrowed("the workspace plan's line is malformed"))?;
    let role = Role::parse(role)
        .ok_or_else(|| Cow::Borrowed("the workspace plan names an unknown role"))?;
    Ok((role, path))
}

/// `entry` beside the plan's earlier entries: at most `MAX_PLAN`, and no
/// two of them one directory or nested, since an account's views never
/// overlap.
fn admit_entry(
    admission: &dyn allocation::Reservations,
    plan: &mut Vec<Entry>,
    (role, path): (Role, &str),
) -> Result<(), Cow<'static, str>> {
    if plan.len() >= MAX_PLAN {
        return Err(plan_refusal(
            admission,
            format_args!("{FINAL}the workspace plan names more than {MAX_PLAN} directories"),
        ));
    }
    workload_grants::validate_role(role, path.as_bytes())
        .map_err(|why| plan_refusal(admission, format_args!("{FINAL}{why}")))?;
    if let Some(other) = plan
        .iter()
        .find(|other| workload_grants::overlapping(&other.path, path))
    {
        return Err(plan_refusal(
            admission,
            format_args!(
                "{FINAL}the workspace plan's {} and {} overlap",
                other.path, path
            ),
        ));
    }
    let entry = Entry {
        role,
        path: allocation::string_in(admission, path).map_err(|_| Cow::Borrowed("out of memory"))?,
    };
    allocation::push_in(admission, plan, entry).map_err(|_| Cow::Borrowed("out of memory"))
}

/// Exactly `N` words separated by single spaces.
fn words<const N: usize>(text: &str) -> Option<[&str; N]> {
    let mut words = text.split(' ');
    let mut out = [""; N];
    for slot in &mut out {
        *slot = words.next()?;
    }
    words.next().is_none().then_some(out)
}

/// `native`, `native-glibc`, or a declared runtime's td name.
fn runtime_of(word: &str) -> Result<Option<&'static str>, Cow<'static, str>> {
    match word {
        "native" => Ok(None),
        flathub_app::NATIVE_GLIBC => Ok(Some(flathub_app::NATIVE_GLIBC)),
        named => flathub_app::flathub_runtime(named)
            .map(|runtime| Some(runtime.name))
            .ok_or_else(|| Cow::Borrowed("the workspace request names no declared runtime")),
    }
}

fn term_of(
    admission: &dyn allocation::Reservations,
    word: &str,
) -> Result<String, Cow<'static, str>> {
    if valid_term(word) {
        allocation::string_in(admission, word).map_err(|_| Cow::Borrowed("out of memory"))
    } else {
        Err(Cow::Borrowed(
            "the workspace request names no terminal type",
        ))
    }
}

/// One word of a `run` command: `x` and its UTF-8 bytes in lowercase hex,
/// with no NUL, so any argument, an empty one included, is one word; none
/// for a word that is not one.
fn argument(
    admission: &dyn allocation::Reservations,
    word: &str,
) -> Result<Option<String>, Cow<'static, str>> {
    let Some(hex) = word.strip_prefix('x') else {
        return Ok(None);
    };
    let (pairs, odd) = hex.as_bytes().as_chunks::<2>();
    if !odd.is_empty() {
        return Ok(None);
    }
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    if pairs.iter().any(|[high, low]| {
        digit(*high).is_none() || digit(*low).is_none() || (*high == b'0' && *low == b'0')
    }) {
        return Ok(None);
    }
    let mut bytes = allocation::with_capacity_in(admission, pairs.len())
        .map_err(|_| Cow::Borrowed("out of memory"))?;
    for [high, low] in pairs {
        let (Some(high), Some(low)) = (digit(*high), digit(*low)) else {
            return Ok(None);
        };
        allocation::push_in(admission, &mut bytes, (high << 4) | low)
            .map_err(|_| Cow::Borrowed("out of memory"))?;
    }
    Ok(String::from_utf8(bytes)
        .ok()
        .filter(|argument| !argument.contains('\0')))
}

/// td-sandbox's relay's terminal type grammar.
fn valid_term(term: &str) -> bool {
    !term.is_empty()
        && term.len() <= MAX_TERM
        && term
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.+".contains(&byte))
}

/// Only the primary human's programs, by the connecting socket's kernel
/// credentials: never root, an application's or a sandbox's own account.
fn admitted(peer: io::Result<u32>) -> bool {
    matches!(peer, Ok(uid) if uid == primary_account::UID)
}

/// One printable line of at most `MAX_REASON` bytes, never without a
/// reason: a refused allocation, whose error is empty, is said as one.
const REFUSAL_BYTES: usize = b"refused ".len() + MAX_REASON + 1;

fn refusal<'a>(why: &str, bytes: &'a mut [u8; REFUSAL_BYTES]) -> io::Result<&'a [u8]> {
    let why = reason(why);
    let mut out = bytes.as_mut_slice();
    out.write_all(b"refused ")?;
    for c in why.chars().take(MAX_REASON) {
        let byte = u8::try_from(c)
            .ok()
            .filter(|byte| (b' '..=b'~').contains(byte))
            .unwrap_or(b'?');
        out.write_all(&[byte])?;
    }
    out.write_all(b"\n")?;
    let used = REFUSAL_BYTES - out.len();
    bytes.get(..used).ok_or(io::ErrorKind::InvalidData.into())
}

fn reason(why: &str) -> &str {
    if why.is_empty() {
        "out of memory"
    } else {
        why
    }
}

fn refuse(stream: &mut UnixStream, why: &str) {
    if let Ok(line) = refusal(why, &mut [0; REFUSAL_BYTES]) {
        let _ = stream.write_all(line);
    }
}

fn request_message(admission: &dyn allocation::Reservations, reason: impl fmt::Display) -> String {
    allocation::format_in(admission, format_args!("{reason}")).unwrap_or_default()
}

/// `why` a deletion ended before the emptying, said as that (`UNTOUCHED`);
/// without memory for the word, without it.
fn untouched(admission: &dyn allocation::Reservations, why: &str) -> String {
    if why.is_empty() {
        return String::new();
    }
    request_message(admission, format_args!("{UNTOUCHED}{why}"))
}

fn request_io(admission: &dyn allocation::Reservations, error: io::Error) -> String {
    if error.kind() == io::ErrorKind::OutOfMemory {
        return String::new();
    }
    request_message(admission, error)
}

fn plan_refusal(
    admission: &dyn allocation::Reservations,
    args: fmt::Arguments<'_>,
) -> Cow<'static, str> {
    allocation::format_in(admission, args)
        .map(Cow::Owned)
        .unwrap_or(Cow::Borrowed("final: invalid workspace plan"))
}

fn read_error(admission: &dyn allocation::Reservations, error: io::Error) -> Cow<'static, str> {
    if error.kind() == io::ErrorKind::OutOfMemory {
        return Cow::Borrowed("out of memory");
    }
    allocation::format_in(admission, format_args!("{error}"))
        .map(Cow::Owned)
        .unwrap_or(Cow::Borrowed("the workspace request could not be read"))
}

fn read_request(
    admission: &dyn allocation::Reservations,
    stream: &mut UnixStream,
) -> Result<Request, Cow<'static, str>> {
    let deadline = Instant::now() + REQUEST_DEADLINE;
    let mut line =
        allocation::with_capacity_in(admission, 256).map_err(|_| Cow::Borrowed("out of memory"))?;
    read_line(admission, stream, deadline, request_limit, &mut line)?;
    let mut layout = crate::sandbox_layout::Layout::default();
    let mapped = line.starts_with(b"mounts ");
    if mapped {
        let count = std::str::from_utf8(&line)
            .ok()
            .and_then(|s| s.strip_prefix("mounts "))
            .and_then(|s| s.strip_suffix('\n'))
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| (1..=crate::sandbox_layout::MAX_MOUNTS).contains(n))
            .ok_or_else(|| Cow::Borrowed("invalid sandbox mount count"))?;
        for _ in 0..count {
            read_line(admission, stream, deadline, |_| 2050, &mut line)?;
            let fields = std::str::from_utf8(&line)
                .ok()
                .and_then(|s| s.strip_suffix('\n'))
                .ok_or_else(|| Cow::Borrowed("invalid sandbox mount row"))?;
            layout
                .row_in(admission, fields)
                .map_err(|e| read_error(admission, e))?;
        }
        read_line(admission, stream, deadline, request_limit, &mut line)?;
    }
    let mut request = Request::parse(admission, &line)?;
    if mapped {
        let Verb::Launch(launch) = &mut request.verb else {
            return Err(Cow::Borrowed("mounts require a sandbox launch"));
        };
        launch.mounts = layout;
    }
    if let Verb::Instance(instance) = &mut request.verb {
        read_plan(
            admission,
            stream,
            deadline,
            MAX_INSTANCE_REQUEST.saturating_sub(line.len()),
            &mut instance.plan,
            &mut line,
        )?;
    }
    // The timeout is the socket's, which the jail inherits.
    stream
        .set_read_timeout(None)
        .map_err(|e| read_error(admission, e))?;
    Ok(request)
}

/// A workspace instance's plan, after its request's line: a line per
/// directory (`plan_entry`), then `end`, all of it within `budget` bytes
/// and by `deadline`.
fn read_plan(
    admission: &dyn allocation::Reservations,
    stream: &mut UnixStream,
    deadline: Instant,
    mut budget: usize,
    plan: &mut Vec<Entry>,
    line: &mut Vec<u8>,
) -> Result<(), Cow<'static, str>> {
    loop {
        read_line(admission, stream, deadline, |_| budget, line)?;
        if line.as_slice() == PLAN_END {
            return Ok(());
        }
        budget = budget.saturating_sub(line.len());
        admit_entry(admission, plan, plan_entry(line)?)?;
    }
}

/// One line, its newline included: byte by byte, so nothing after it is
/// taken, within the bound `bound` sets for what it has read and by
/// `deadline`.
fn read_line(
    admission: &dyn allocation::Reservations,
    stream: &mut UnixStream,
    deadline: Instant,
    bound: impl Fn(&[u8]) -> usize,
    line: &mut Vec<u8>,
) -> Result<(), Cow<'static, str>> {
    line.clear();
    let mut byte = [0u8; 1];
    while line.last() != Some(&b'\n') {
        if line.len() >= bound(line) {
            return Err(Cow::Borrowed("the workspace request is too long"));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Cow::Borrowed("the workspace request timed out"));
        }
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|e| read_error(admission, e))?;
        match stream.read(&mut byte) {
            Ok(0) => return Err(Cow::Borrowed("the workspace request ended early")),
            Ok(_) => allocation::extend_from_slice_in(admission, line, &byte)
                .map_err(|_| Cow::Borrowed("out of memory"))?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(Cow::Borrowed("the workspace request timed out"))
            }
            Err(e) => return Err(read_error(admission, e)),
        }
    }
    Ok(())
}

/// The launch spec root writes (applications/jail.md, "The `workspace`
/// kind"): the development profile, sharing the host's network only for a
/// sandbox whose network row is `host`, the request's runtime, td-sandbox
/// as the entry and the account's home. Nothing else: the views td-jail
/// binds come from the account's manifest.
fn spec_text(
    admission: &dyn allocation::Reservations,
    network: Network,
    runtime: Option<&str>,
    entry: &Path,
    home: &Path,
    personal_home_path: bool,
) -> Result<String, String> {
    let profile = match network {
        Network::Host => "profile=development\n",
        Network::Off => "profile=development-offline\n",
    };
    let [prefix, runtime, suffix] = match runtime {
        Some(runtime) => ["runtime=", runtime, "\n"],
        None => ["", "", ""],
    };
    let parts = [
        "format=1\n",
        profile,
        prefix,
        runtime,
        suffix,
        "entry=",
        spec_line(admission, entry)?,
        "\n",
        "home=",
        spec_line(admission, home)?,
        "\n",
        if personal_home_path {
            "home-location=personal\n"
        } else {
            ""
        },
    ];
    let mut spec = String::new();
    allocation::reserve_string_in(
        admission,
        &mut spec,
        parts.iter().map(|part| part.len()).sum(),
    )
    .map_err(refused)?;
    for part in parts {
        allocation::push_str_in(admission, &mut spec, part).map_err(refused)?;
    }
    Ok(spec)
}

/// Where a workspace instance's spec finds its account and the human:
/// the account's home and scratch tree, and the human's home, below which
/// its plan's paths lie and its views are bound.
struct Places<'a> {
    home: &'a Path,
    scratch: &'a Path,
    human: &'a Path,
}

/// A workspace instance's spec (applications/jail.md, "The `workspace`
/// kind"): its profile, its runtime, td-agent as the entry with td-txt
/// beside it, the account's home, for `development` the four persistent
/// scratch directories of the account's own tree, and a line per plan
/// entry, by role in the spec's order, naming the human's directory, which
/// td-jail binds from the account's manifest's view of it.
fn instance_spec(
    admission: &dyn allocation::Reservations,
    instance: &Instance,
    entry: &Path,
    program: &Path,
    places: &Places<'_>,
) -> Result<String, String> {
    let mut spec = allocation::string_in(admission, "format=1\n").map_err(refused)?;
    let mut put = |parts: &[&str]| {
        parts
            .iter()
            .try_for_each(|part| allocation::push_str_in(admission, &mut spec, part))
            .map_err(refused)
    };
    if instance.profile == Profile::Development {
        put(&["profile=development\n"])?;
    }
    if let Some(runtime) = instance.runtime {
        put(&["runtime=", runtime, "\n"])?;
    }
    put(&["entry=", spec_line(admission, entry)?, "\n"])?;
    put(&["program=", spec_line(admission, program)?, "\n"])?;
    put(&["home=", spec_line(admission, places.home)?, "\n"])?;
    if instance.profile == Profile::Development {
        for name in accounts::SCRATCH_NAMES {
            let directory = joined_in(admission, places.scratch, name.as_ref())?;
            put(&["scratch=", spec_line(admission, &directory)?, "\n"])?;
        }
    }
    for role in Role::ALL {
        for entry in instance.plan.iter().filter(|entry| entry.role == *role) {
            let directory = joined_in(admission, places.human, entry.path.as_ref())?;
            put(&[role.as_str(), "=", spec_line(admission, &directory)?, "\n"])?;
        }
    }
    Ok(spec)
}

/// `path` as one spec line's value.
fn spec_line<'a>(
    admission: &dyn allocation::Reservations,
    path: &'a Path,
) -> Result<&'a str, String> {
    path.to_str()
        .filter(|text| text.len() <= MAX_PATH && !text.contains(['\n', '\0']))
        .ok_or_else(|| {
            request_message(
                admission,
                format_args!("{} cannot be a spec line", path.display()),
            )
        })
}

fn home_path(kind: Kind, uid: u32, storage: &mut [u8; 64]) -> Result<&Path, String> {
    kind.format_home(uid, |args| allocation::format_into(storage, args))
        .map(Path::new)
        .map_err(|_| String::new())
}

fn request_text(
    admission: &dyn allocation::Reservations,
    args: fmt::Arguments<'_>,
) -> Result<String, String> {
    allocation::format_in(admission, args).map_err(|_| String::new())
}

fn joined_in(
    admission: &dyn allocation::Reservations,
    base: &Path,
    name: &OsStr,
) -> Result<PathBuf, String> {
    let (base, name) = (base.as_os_str().as_bytes(), name.as_bytes());
    let slash = !base.is_empty() && !base.ends_with(b"/");
    let length = base
        .len()
        .checked_add(usize::from(slash))
        .and_then(|n| n.checked_add(name.len()))
        .ok_or_else(String::new)?;
    let mut bytes = allocation::with_capacity_in(admission, length).map_err(refused)?;
    allocation::extend_from_slice_in(admission, &mut bytes, base).map_err(refused)?;
    if slash {
        allocation::push_in(admission, &mut bytes, b'/').map_err(refused)?;
    }
    allocation::extend_from_slice_in(admission, &mut bytes, name).map_err(refused)?;
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

/// Launch `id`'s spec for `uid` below root's spec tree: in the account's
/// directory there, root's, of the account's group, exactly mode 0710, so
/// td-jail reaches its spec without listing.
fn spec_path(
    admission: &dyn allocation::Reservations,
    uid: u32,
    id: u64,
) -> Result<PathBuf, String> {
    specs().spec(admission, uid, id)
}

impl SpecTree<'_> {
    fn spec(
        &self,
        admission: &dyn allocation::Reservations,
        uid: u32,
        id: u64,
    ) -> Result<PathBuf, String> {
        let mut digits = [0; 32];
        let suffix = allocation::format_into(&mut digits, format_args!("{uid}/{id}"))
            .map_err(|_| String::new())?;
        joined_in(admission, self.root, suffix.as_ref())
    }

    /// Writes `text` as launch `id`'s spec for `uid`: a new single-link
    /// file, the tree owner's and the account's group's, mode 0640,
    /// removed again when any step after its creation fails.
    fn write(
        &self,
        admission: &dyn allocation::Reservations,
        uid: u32,
        id: u64,
        text: &str,
    ) -> Result<PathBuf, String> {
        let path = self.spec(admission, uid, id)?;
        let root = owned_directory(admission, self.root, self.owner)?;
        let directory = grant_views::account_directory_of(&root, uid, self.owner.0)?;
        let mut digits = [0; 20];
        let name = allocation::format_into(&mut digits, format_args!("{id}"))
            .map_err(|_| String::new())?;
        let mut storage = [0; 64];
        let pinned = fd_entry(&directory, Some(name.as_ref()), &mut storage)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(pinned)
            .map_err(|e| {
                request_message(admission, format_args!("create the workspace spec: {e}"))
            })?;
        let written = std::os::unix::fs::fchown(&file, Some(self.owner.0), Some(uid))
            .and_then(|()| file.set_permissions(fs::Permissions::from_mode(0o640)))
            .and_then(|()| file.write_all(text.as_bytes()))
            .map_err(|e| request_message(admission, format_args!("write the workspace spec: {e}")));
        if let Err(why) = written {
            let _ = fs::remove_file(pinned);
            return Err(why);
        }
        Ok(path)
    }

    /// The tree, emptied: a service that starts again has no launch left,
    /// since every jail ends with the service that started it. It and
    /// every directory on its way from `base` are the owner's, with no
    /// other writer; the tree is exactly mode 0755.
    fn prepare(&self, admission: &dyn allocation::Reservations) -> Result<(), String> {
        let parent = self
            .root
            .parent()
            .ok_or_else(|| request_message(admission, "the spec tree has no parent"))?;
        ensure_parents(admission, self.base, parent, self.owner)?;
        match fs::remove_dir_all(self.root) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(request_message(
                    admission,
                    format_args!("clear the workspace spec tree: {e}"),
                ))
            }
        }
        fs::DirBuilder::new()
            .mode(0o755)
            .create(self.root)
            .map_err(|e| {
                request_message(
                    admission,
                    format_args!("create the workspace spec tree: {e}"),
                )
            })?;
        let tree = owned_directory(admission, self.root, self.owner)?;
        tree.set_permissions(fs::Permissions::from_mode(0o755))
            .map_err(|e| request_io(admission, e))
    }
}

/// The directory at `path`, reached without following a link at its last
/// name, `owner`'s, with no other writer.
fn owned_directory(
    admission: &dyn allocation::Reservations,
    path: &Path,
    owner: (u32, u32),
) -> Result<fs::File, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_DIRECTORY)
        .open(path)
        .map_err(|e| request_message(admission, format_args!("open {}: {e}", path.display())))?;
    let metadata = file.metadata().map_err(|e| request_io(admission, e))?;
    if !metadata.is_dir()
        || (metadata.uid(), metadata.gid()) != owner
        || metadata.mode() & 0o022 != 0
    {
        return Err(request_message(
            admission,
            format_args!("workspace spec tree {} is not root's alone", path.display()),
        ));
    }
    Ok(file)
}

/// Every directory from `base` down to `through`, made when absent as the
/// other intakes make theirs, `owner`'s with no other writer: `/run`,
/// `/run/td-authd` and the primary human's directory below it.
fn ensure_parents(
    admission: &dyn allocation::Reservations,
    base: &Path,
    through: &Path,
    owner: (u32, u32),
) -> Result<(), String> {
    if !through.starts_with(base) {
        return Err(request_message(
            admission,
            "the workspace intake lies outside its base",
        ));
    }
    // From `base` down: the ancestors below `through`'s depth counted
    // first, each one taken again by its depth, so nothing is collected.
    let depth = through
        .ancestors()
        .take_while(|path| path.starts_with(base))
        .count();
    for below in (0..depth).rev() {
        let Some(path) = through.ancestors().nth(below) else {
            continue;
        };
        match fs::DirBuilder::new().mode(0o755).create(path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(request_io(admission, e)),
        }
        let metadata = fs::symlink_metadata(path).map_err(|e| request_io(admission, e))?;
        if !metadata.is_dir()
            || (metadata.uid(), metadata.gid()) != owner
            || metadata.mode() & 0o7022 != 0
        {
            return Err(request_message(
                admission,
                format_args!(
                    "workspace intake directory {} is not protected",
                    path.display()
                ),
            ));
        }
    }
    Ok(())
}

/// A declared runtime the request names must be installed: its store's
/// `current` below `store` exists. td-jail holds it at the launch and
/// remains the authority; this only refuses, before the answer, what the
/// human can mend, since a failure after it reaches only root's log.
/// `native-glibc` is td's own glibc and installs nothing.
fn require_runtime(
    admission: &dyn allocation::Reservations,
    store: &Path,
    runtime: Option<&str>,
) -> Result<(), String> {
    let Some(runtime) = runtime.filter(|runtime| *runtime != flathub_app::NATIVE_GLIBC) else {
        return Ok(());
    };
    let mut storage = [0; 128];
    let suffix = allocation::format_into(
        &mut storage,
        format_args!("{runtime}/{}", flathub_app::CURRENT),
    )
    .map_err(|_| String::new())?;
    let current = joined_in(admission, store, suffix.as_ref())?;
    match fs::symlink_metadata(current) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(request_message(
            admission,
            format_args!("the runtime {runtime} is not installed; install it in td-software"),
        )),
        Err(e) => Err(request_message(
            admission,
            format_args!("inspect the runtime {runtime}: {e}"),
        )),
    }
}

/// The credential helper's command: td-login switches to the account and
/// places it in its delegation, and `workspace-exec` checks both before it
/// runs td-jail with `command`, behind a sandbox's relay of `relay`, or
/// as a workspace instance's entry's arguments.
fn helper(
    uid: u32,
    launcher: u32,
    spec: &Path,
    relay: Option<(Mode, &str)>,
    command: &[String],
) -> Command {
    let mut helper = Command::new("/bin/td-login");
    helper
        .args(["exec-service-as", &format!("tdw{uid}"), "--"])
        .args([
            "/bin/td-authd",
            "workspace-exec",
            &uid.to_string(),
            &launcher.to_string(),
        ])
        .arg(spec);
    if let Some((mode, term)) = relay {
        helper.args([mode.as_str(), term]);
    }
    helper.arg("--").args(command);
    helper
}

/// A copy of `words` in fallibly grown storage.
fn copied(
    admission: &dyn allocation::Reservations,
    words: &[impl AsRef<str>],
) -> Result<Vec<String>, String> {
    let mut copy = allocation::with_capacity_in(admission, words.len()).map_err(refused)?;
    for word in words {
        allocation::push_in(
            admission,
            &mut copy,
            allocation::string_in(admission, word.as_ref()).map_err(refused)?,
        )
        .map_err(refused)?;
    }
    Ok(copy)
}

/// What `workspace-exec` runs: td-jail's workspace kind, tied to root's
/// service as its launcher, with the root-owned spec, and either
/// td-sandbox's relay running `command` through a relay of `mode` of type
/// `term`, or for a workspace instance its entry with `command` as its
/// arguments.
struct Exec {
    uid: u32,
    launcher: u32,
    spec: PathBuf,
    relay: Option<(Mode, String)>,
    command: Vec<String>,
}

impl Exec {
    /// `UID LAUNCHER SPEC [MODE TERM] -- WORD...`: a sandbox's or
    /// workspace's uid, root's service's pid, that uid's spec below root's
    /// tree, a sandbox relay's mode and terminal type, and a command or a
    /// workspace instance's entry's arguments.
    fn parse(
        admission: &dyn allocation::Reservations,
        arguments: &[String],
    ) -> Result<Self, String> {
        const USAGE: &str = "workspace-exec requires UID LAUNCHER SPEC [MODE TERM] -- WORD...";
        let [uid, launcher, spec, rest @ ..] = arguments else {
            return Err(request_message(admission, USAGE));
        };
        let (relay, separator, command) = match rest {
            [separator, command @ ..] if separator == "--" => (None, separator, command),
            [mode, term, separator, command @ ..] => {
                let mode = Mode::parse(mode)
                    .ok_or_else(|| request_message(admission, "invalid workspace relay mode"))?;
                if !valid_term(term) {
                    return Err(request_message(
                        admission,
                        "invalid workspace terminal type",
                    ));
                }
                (
                    Some((
                        mode,
                        allocation::string_in(admission, term).map_err(refused)?,
                    )),
                    separator,
                    command,
                )
            }
            _ => return Err(request_message(admission, USAGE)),
        };
        let uid = application::workload_uid_in(admission, uid)?;
        let launcher = launcher
            .parse::<u32>()
            .ok()
            .filter(|pid| *pid > 0 && canonical_decimal(launcher))
            .ok_or_else(|| request_message(admission, "invalid workspace launcher"))?;
        let id = spec
            .strip_prefix(WORKSPACE_SPECS)
            .and_then(|rest| rest.strip_prefix('/'))
            .and_then(|rest| rest.split_once('/'))
            .filter(|(account, _)| {
                canonical_decimal(account) && account.parse::<u32>().is_ok_and(|n| n == uid)
            })
            .and_then(|(_, id)| id.parse::<u64>().ok().filter(|_| canonical_decimal(id)))
            .ok_or_else(|| {
                request_message(
                    admission,
                    "the workspace spec is not root's for this account",
                )
            })?;
        if separator != "--"
            || command.first().is_none_or(String::is_empty)
            || command.len() > MAX_ARGUMENTS
            || command.iter().any(|word| word.contains('\0'))
        {
            return Err(request_message(admission, "invalid workspace command"));
        }
        Ok(Self {
            uid,
            launcher,
            spec: spec_path(admission, uid, id)?,
            relay,
            command: copied(admission, command)?,
        })
    }

    fn jail(&self) -> Command {
        let mut command = Command::new("/bin/td-jail");
        command
            .args(["--workspace", &self.launcher.to_string()])
            .arg(&self.spec);
        if let Some((mode, term)) = &self.relay {
            command.args(["--inside", mode.as_str(), term]);
        }
        command.args(&self.command).env_clear().current_dir("/");
        command
    }
}

/// `workspace-exec`, run as the sandbox's or workspace's account: its
/// credentials and session leaf checked, then td-jail in its place, the
/// connection still its standard input and output.
pub(crate) fn exec(arguments: &[String]) -> Result<(), String> {
    let admission = allocation::Alloc::UNLIMITED;
    let launch = Exec::parse(&admission, arguments)?;
    require_form(&admission, &accounts::load()?, &launch)?;
    application::check_process(&admission, launch.uid)?;
    Err(request_message(
        &admission,
        format_args!("exec td-jail: {}", launch.jail().exec()),
    ))
}

/// A relay is a sandbox's, and only a workspace slot's instance has none:
/// `launch`'s uid must be a ledger row of the kind its form names.
fn require_form(
    admission: &dyn allocation::Reservations,
    ledger: &accounts::Ledger,
    launch: &Exec,
) -> Result<(), String> {
    let kind = match launch.relay {
        Some(_) => Kind::Sandbox,
        None => Kind::Workspace,
    };
    match ledger.name(kind, launch.uid) {
        Some(_) => Ok(()),
        None => Err(request_message(
            admission,
            format_args!(
                "workspace-exec's form is a {}'s, and {} is none",
                kind.as_str(),
                launch.uid
            ),
        )),
    }
}

/// `workspace-empty UID`, run as a deleted sandbox's or workspace's
/// account: its credentials and session leaf checked, then everything in
/// its home removed, the home itself kept, and the same in each directory
/// of its scratch tree. Root never walks a tree the account
/// controls; the account removes only what it may.
pub(crate) fn empty(arguments: &[String]) -> Result<(), String> {
    let admission = allocation::Alloc::UNLIMITED;
    let [uid] = arguments else {
        return Err(request_message(&admission, "workspace-empty requires UID"));
    };
    let uid = application::workload_uid_in(&admission, uid)?;
    application::check_process(&admission, uid)?;
    let mut storage = [0; 64];
    let home = Kind::Sandbox
        .format_home(uid, |args| allocation::format_into(&mut storage, args))
        .map_err(|_| String::new())?;
    empty_account(
        &admission,
        Path::new(home),
        Path::new(accounts::DIRECTORY),
        uid,
    )
}

/// Hold the scratch tree and admit the shared traversal stack before touching the home.
fn empty_account(
    admission: &dyn allocation::Reservations,
    home: &Path,
    state: &Path,
    uid: u32,
) -> Result<(), String> {
    let mut storage = [0; 48];
    let suffix = allocation::format_into(&mut storage, format_args!("{}/{uid}", accounts::SCRATCH))
        .map_err(|_| String::new())?;
    let tree = joined_in(admission, state, suffix.as_ref())?;
    let scratch = match OpenOptions::new()
        .read(true)
        .custom_flags(O_PATH | O_NOFOLLOW | O_DIRECTORY)
        .open(&tree)
    {
        Ok(handle) => Some(handle),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(request_message(
                admission,
                format_args!("inspect {}: {e}", tree.display()),
            ))
        }
    };
    let mut levels = allocation::with_capacity_in(admission, EMPTY_DEPTH).map_err(refused)?;
    walk_home(admission, &mut levels, home, uid, None)?;
    if let Some(scratch) = scratch {
        let mut storage = [0; 64];
        for name in accounts::SCRATCH_NAMES {
            let directory = fd_entry(&scratch, Some(name.as_ref()), &mut storage)?;
            walk_home(admission, &mut levels, directory, uid, Some(0o1777))?;
        }
    }
    Ok(())
}

/// The command root runs to empty the home of the account `uid`: as the
/// account, through the credential helper that places it in its
/// delegation.
fn emptier(uid: u32) -> Command {
    let mut command = Command::new("/bin/td-login");
    command
        .args(["exec-service-as", &format!("tdw{uid}"), "--"])
        .args(["/bin/td-authd", "workspace-empty", &uid.to_string()]);
    command
}

/// One directory being emptied: its descriptor, its listing, and its name
/// in the directory above, none for the home.
struct Level {
    directory: fs::File,
    entries: fs::ReadDir,
    name: Option<std::ffi::OsString>,
}

/// A Linux fd component and, when supplied, one native directory entry.
fn fd_entry<'a>(
    file: &fs::File,
    name: Option<&OsStr>,
    storage: &'a mut [u8],
) -> Result<&'a Path, String> {
    let mut cursor = io::Cursor::new(&mut *storage);
    write!(cursor, "/proc/self/fd/{}", file.as_raw_fd()).map_err(|_| String::new())?;
    if let Some(name) = name {
        cursor
            .write_all(b"/")
            .and_then(|()| cursor.write_all(name.as_bytes()))
            .map_err(|_| String::new())?;
    }
    let used = cursor.position() as usize;
    Ok(Path::new(OsStr::from_bytes(
        storage.get(..used).ok_or_else(String::new)?,
    )))
}

fn directory_handle(
    admission: &dyn allocation::Reservations,
    path: &Path,
) -> Result<fs::File, String> {
    OpenOptions::new()
        .read(true)
        .custom_flags(O_PATH | O_NOFOLLOW | O_DIRECTORY)
        .open(path)
        .map_err(|e| request_message(admission, format_args!("open {}: {e}", path.display())))
}

impl Level {
    fn open(
        admission: &dyn allocation::Reservations,
        handle: &fs::File,
        path: &Path,
        name: Option<OsString>,
    ) -> Result<Self, String> {
        let mut storage = [0; 32];
        let pinned = fd_entry(handle, None, &mut storage)?;
        fs::set_permissions(pinned, fs::Permissions::from_mode(0o700)).map_err(|e| {
            request_message(
                admission,
                format_args!("open {} to its owner: {e}", path.display()),
            )
        })?;
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(O_DIRECTORY)
            .open(pinned)
            .map_err(|e| {
                request_message(admission, format_args!("open {}: {e}", path.display()))
            })?;
        let entries = fs::read_dir(fd_entry(&directory, None, &mut storage)?).map_err(|e| {
            request_message(admission, format_args!("list {}: {e}", path.display()))
        })?;
        Ok(Self {
            directory,
            entries,
            name,
        })
    }
}

/// Walk with the caller’s reserved stack, checking ownership before chmod.
/// Hold the top descriptor across passes and restore scratch mode through
/// that same descriptor on either success or traversal failure.
fn walk_home(
    admission: &dyn allocation::Reservations,
    levels: &mut Vec<Level>,
    home: &Path,
    uid: u32,
    restore: Option<u32>,
) -> Result<(), String> {
    let handle = directory_handle(admission, home)?;
    if handle
        .metadata()
        .map_err(|e| request_io(admission, e))?
        .uid()
        != uid
    {
        return Err(request_message(
            admission,
            format_args!("{} is not the account's", home.display()),
        ));
    }
    let result = (|| {
        for _ in 0..EMPTY_PASSES {
            let top = Level::open(admission, &handle, home, None)?;
            allocation::push_in(admission, levels, top).map_err(refused)?;
            empty_pass(admission, levels)?;
            if Level::open(admission, &handle, home, None)?
                .entries
                .next()
                .is_none()
            {
                return Ok(());
            }
        }
        Err(request_message(
            admission,
            format_args!(
                "{} was not empty after {EMPTY_PASSES} walks",
                home.display()
            ),
        ))
    })();
    levels.clear();
    if let Some(mode) = restore {
        let mut storage = [0; 32];
        let restored = fs::set_permissions(
            fd_entry(&handle, None, &mut storage)?,
            fs::Permissions::from_mode(mode),
        )
        .map_err(|e| request_message(admission, format_args!("reopen {}: {e}", home.display())));
        return result.and(restored);
    }
    result
}

fn empty_pass(
    admission: &dyn allocation::Reservations,
    levels: &mut Vec<Level>,
) -> Result<(), String> {
    // Linux NAME_MAX is 255 bytes, including non-UTF-8 names.
    let mut storage = [0; 32 + 255];
    while let Some(level) = levels.last_mut() {
        let Some(entry) = level.entries.next() else {
            let done = levels.pop();
            if let (Some(done), Some(parent)) = (done, levels.last()) {
                if let Some(name) = &done.name {
                    let path = fd_entry(&parent.directory, Some(name), &mut storage)?;
                    drop(done);
                    fs::remove_dir(path).map_err(|e| {
                        request_message(admission, format_args!("remove a directory: {e}"))
                    })?;
                }
            }
            continue;
        };
        let name = entry
            .map_err(|e| request_message(admission, format_args!("list the home: {e}")))?
            .file_name();
        let path = fd_entry(&level.directory, Some(&name), &mut storage)?;
        let metadata = fs::symlink_metadata(path)
            .map_err(|e| request_message(admission, format_args!("inspect: {e}")))?;
        if metadata.is_dir() {
            if levels.len() >= EMPTY_DEPTH {
                return Err(request_message(admission, format_args!("the home nests deeper than {EMPTY_DEPTH} directories; empty it from its shell")));
            }
            let handle = directory_handle(admission, path)?;
            let child = Level::open(admission, &handle, path, Some(name))?;
            allocation::push_in(admission, levels, child).map_err(refused)?;
        } else {
            fs::remove_file(path)
                .map_err(|e| request_message(admission, format_args!("remove a file: {e}")))?;
        }
    }
    Ok(())
}

fn open_home(home: &Path) -> io::Result<fs::File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_DIRECTORY)
        .open(home)
}

/// The account `uid`'s home, opened by root without following a link and
/// required to be the account's: root reads only its top-level listing
/// and one fixed name in it, and walks nothing.
fn owned_home(
    admission: &dyn allocation::Reservations,
    home: &Path,
    uid: u32,
) -> Result<fs::File, String> {
    let directory = open_home(home)
        .map_err(|e| request_message(admission, format_args!("open {}: {e}", home.display())))?;
    let owner = directory
        .metadata()
        .map_err(|e| request_io(admission, e))?
        .uid();
    if owner != uid {
        return Err(request_message(
            admission,
            format_args!("{} is not the account's", home.display()),
        ));
    }
    Ok(directory)
}

/// `owned_home`, or none while the account's creation is still to be
/// completed: the home is absent, or root's, private and empty as td-firstboot
/// makes it before it gives it to the account.
fn begun_home(
    admission: &dyn allocation::Reservations,
    home: &Path,
    uid: u32,
    root: u32,
) -> Result<Option<fs::File>, String> {
    let directory = match open_home(home) {
        Ok(directory) => directory,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(request_message(
                admission,
                format_args!("open {}: {e}", home.display()),
            ))
        }
    };
    let metadata = directory.metadata().map_err(|e| request_io(admission, e))?;
    if metadata.uid() == uid {
        return Ok(Some(directory));
    }
    let mut listing = fs::read_dir(fd_entry(&directory, None, &mut [0; 32])?)
        .map_err(|e| request_message(admission, format_args!("list {}: {e}", home.display())))?;
    if metadata.uid() != root || metadata.mode() & 0o7777 & !0o700 != 0 || listing.next().is_some()
    {
        return Err(request_message(
            admission,
            format_args!("{} is neither the account's nor a new one", home.display()),
        ));
    }
    Ok(None)
}

fn mark_path<'a>(directory: &fs::File, storage: &'a mut [u8]) -> Result<&'a Path, String> {
    fd_entry(directory, Some(DELETED_MARK.as_ref()), storage)
}

/// Whether `path` is root's deletion mark: a regular file `marker`, root
/// on a running system, owns, never a link or anything the account made.
fn is_mark(path: &Path, marker: u32) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && meta.uid() == marker)
}

/// Whether the account `uid`'s home bears the deletion mark `marker` made.
fn marked(
    admission: &dyn allocation::Reservations,
    home: &Path,
    uid: u32,
    marker: u32,
) -> Result<bool, String> {
    match begun_home(admission, home, uid, marker)? {
        Some(directory) => Ok(is_mark(mark_path(&directory, &mut [0; 64])?, marker)),
        None => Ok(false),
    }
}

/// Whether the account `uid`'s home holds anything but the deletion mark,
/// from its top-level listing alone.
fn holds_files(
    admission: &dyn allocation::Reservations,
    home: &Path,
    uid: u32,
    marker: u32,
) -> Result<bool, String> {
    let Some(directory) = begun_home(admission, home, uid, marker)? else {
        return Ok(false);
    };
    let mut storage = [0; 64];
    for entry in fs::read_dir(fd_entry(&directory, None, &mut storage)?)
        .map_err(|e| request_message(admission, format_args!("list {}: {e}", home.display())))?
    {
        let name = entry.map_err(|e| request_io(admission, e))?.file_name();
        if name != DELETED_MARK || !is_mark(mark_path(&directory, &mut storage)?, marker) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What the home and the scratch tree below `base` say of the account `uid`.
fn files_state(
    admission: &dyn allocation::Reservations,
    base: &Path,
    home: &Path,
    uid: u32,
    root: u32,
) -> Result<State, String> {
    Ok(State {
        uid,
        deleted: marked(admission, home, uid, root)?,
        held: holds_files(admission, home, uid, root)?
            || scratch_holds(admission, base, uid, root)?,
    })
}

/// Marks the emptied home of the deleted account `uid`: a new file, never
/// one followed through a link.
fn mark_deleted(
    admission: &dyn allocation::Reservations,
    home: &Path,
    uid: u32,
    marker: u32,
) -> Result<(), String> {
    let directory = owned_home(admission, home, uid)?;
    let mut storage = [0; 64];
    let path = mark_path(&directory, &mut storage)?;
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .custom_flags(O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file.sync_all().map_err(|e| request_io(admission, e))?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            return Err(request_message(
                admission,
                format_args!("mark {} deleted: {e}", home.display()),
            ))
        }
    }
    if !is_mark(path, marker) {
        return Err(request_message(
            admission,
            format_args!("{} holds something in place of root's mark", home.display()),
        ));
    }
    Ok(())
}

/// Takes root's mark from the home of the account `uid` created again.
fn unmark(
    admission: &dyn allocation::Reservations,
    home: &Path,
    uid: u32,
    marker: u32,
) -> Result<(), String> {
    let directory = owned_home(admission, home, uid)?;
    let mut storage = [0; 64];
    let path = mark_path(&directory, &mut storage)?;
    if is_mark(path, marker) {
        fs::remove_file(path).map_err(|e| {
            request_message(admission, format_args!("unmark {}: {e}", home.display()))
        })?;
    }
    Ok(())
}

/// Inspect only the top-level listings. Before firstboot opens the parent
/// to the account, it can still be creating or handing over the children.
fn scratch_holds(
    admission: &dyn allocation::Reservations,
    state: &Path,
    uid: u32,
    root: u32,
) -> Result<bool, String> {
    let mut storage = [0; 64];
    let suffix = allocation::format_into(&mut storage, format_args!("{}/{uid}", accounts::SCRATCH))
        .map_err(|_| String::new())?;
    let tree = joined_in(admission, state, suffix.as_ref())?;
    let parent = match OpenOptions::new()
        .read(true)
        .custom_flags(O_PATH | O_NOFOLLOW)
        .open(&tree)
    {
        Ok(parent) => parent,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(request_message(
                admission,
                format_args!("inspect {}: {e}", tree.display()),
            ))
        }
    };
    let owner = parent.metadata().map_err(|e| request_io(admission, e))?;
    if !owner.is_dir() || owner.uid() != root || owner.mode() & 0o7777 & !0o710 != 0 {
        return Err(request_message(admission, "invalid scratch parent"));
    }
    let unpublished = owner.mode() & 0o010 == 0;
    for name in accounts::SCRATCH_NAMES {
        let path = fd_entry(&parent, Some(name.as_ref()), &mut storage)?;
        let directory = match OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | O_DIRECTORY)
            .open(path)
        {
            Ok(directory) => directory,
            Err(e) if unpublished && e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(request_message(
                    admission,
                    format_args!("open {}: {e}", path.display()),
                ))
            }
        };
        let metadata = directory.metadata().map_err(|e| request_io(admission, e))?;
        if metadata.uid() != uid
            && !(unpublished && metadata.uid() == root && metadata.mode() & 0o7777 & !0o700 == 0)
        {
            return Err(request_message(
                admission,
                format_args!("invalid scratch directory {}", path.display()),
            ));
        }
        let mut listing = fs::read_dir(fd_entry(&directory, None, &mut [0; 32])?).map_err(|e| {
            request_message(admission, format_args!("list {}: {e}", path.display()))
        })?;
        if listing.next().is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The account `uid`'s delegation below the unified hierarchy at
/// `cgroups`, opened without following a link; none when it is absent,
/// as before a boot's first launch or preparation.
fn delegation_of(
    admission: &dyn allocation::Reservations,
    cgroups: &Path,
    uid: u32,
) -> Result<Option<fs::File>, String> {
    let name = accounts::delegation(uid)
        .ok_or_else(|| request_message(admission, "the account has no delegation"))?;
    let path = joined_in(
        admission,
        cgroups,
        allocation::format_into(&mut [0; 32], format_args!("{name}"))
            .map_err(|_| String::new())?
            .as_ref(),
    )?;
    match OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_DIRECTORY)
        .open(&path)
    {
        Ok(directory) => Ok(Some(directory)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(request_message(
            admission,
            format_args!("open {}: {e}", path.display()),
        )),
    }
}

/// Whether the delegation `directory` holds a process, below it included,
/// by its `cgroup.events`.
fn populated(
    admission: &dyn allocation::Reservations,
    directory: &fs::File,
) -> Result<bool, String> {
    let mut events = [0u8; MAX_EVENTS as usize];
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(fd_entry(
            directory,
            Some("cgroup.events".as_ref()),
            &mut [0; 64],
        )?)
        .map_err(|e| {
            request_message(admission, format_args!("open the delegation's events: {e}"))
        })?;
    let mut filled = 0;
    while let Some(free) = events.get_mut(filled..).filter(|free| !free.is_empty()) {
        match file.read(free) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                return Err(request_message(
                    admission,
                    format_args!("read the delegation's events: {e}"),
                ))
            }
        }
    }
    let read = events.get(..filled).unwrap_or_default();
    read.split(|byte| *byte == b'\n')
        .find_map(|line| line.strip_prefix(b"populated "))
        .map(|value| value == b"1")
        .ok_or_else(|| request_message(admission, "the delegation's events name no population"))
}

/// Ends every process of the account `uid`'s delegation below `cgroups`,
/// its own subtree included, and waits at most `deadline` for it to hold
/// none: through the delegation's `cgroup.kill`, root's, which the account
/// cannot escape, since it can move no process out of its delegation. An
/// absent or empty delegation has nothing to end.
fn end_processes(
    admission: &dyn allocation::Reservations,
    cgroups: &Path,
    uid: u32,
    deadline: Duration,
) -> Result<(), String> {
    end_processes_by(
        admission,
        cgroups,
        uid,
        deadline,
        Instant::now,
        std::thread::sleep,
    )
}

/// `end_processes`, its deadline measured by `now` and each pause between
/// looks taken by `sleep`: a test's clock tells the deadline from its own
/// scheduling.
fn end_processes_by(
    admission: &dyn allocation::Reservations,
    cgroups: &Path,
    uid: u32,
    deadline: Duration,
    mut now: impl FnMut() -> Instant,
    mut sleep: impl FnMut(Duration),
) -> Result<(), String> {
    let Some(directory) = delegation_of(admission, cgroups, uid)? else {
        return Ok(());
    };
    if !populated(admission, &directory)? {
        return Ok(());
    }
    OpenOptions::new()
        .write(true)
        .custom_flags(O_NOFOLLOW)
        .open(fd_entry(
            &directory,
            Some("cgroup.kill".as_ref()),
            &mut [0; 64],
        )?)
        .and_then(|mut kill| kill.write_all(b"1"))
        .map_err(|e| {
            request_message(admission, format_args!("kill the account's processes: {e}"))
        })?;
    let until = now() + deadline;
    while populated(admission, &directory)? {
        if now() >= until {
            return Err(request_message(
                admission,
                format_args!("the account's processes did not end within {deadline:?}; try again"),
            ));
        }
        sleep(STOP_POLL);
    }
    Ok(())
}

/// What root finds of a sandbox or workspace slot the ledger holds: its
/// account, whether a deletion marked its home, and whether it holds files
/// in its home or any grant row, and for a workspace anything in its
/// scratch tree or any running process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct State {
    uid: u32,
    deleted: bool,
    held: bool,
}

/// The uid of the `kind` account `name`'s ledger row: of that kind alone,
/// never an application's or another kind's of the same name, and never
/// one this adds.
fn account_uid(
    admission: &dyn allocation::Reservations,
    ledger: &accounts::Ledger,
    kind: Kind,
    name: &str,
) -> Result<u32, String> {
    ledger.uid_of(kind, name).ok_or_else(|| {
        request_message(
            admission,
            format_args!("{} {name} has no account", kind.as_str()),
        )
    })
}

/// A launch prepared for its account.
struct Prepared {
    uid: u32,
    spec: PathBuf,
    /// A sandbox's relay mode and terminal type; none for a workspace
    /// instance, whose entry speaks on the channel itself.
    relay: Option<(Mode, String)>,
    command: Vec<String>,
    /// A workspace instance's launch id, under which its plan holds its
    /// account's views until it ends.
    held: Option<u64>,
    _kvm: Option<KvmNode>,
}

impl Drop for Prepared {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.spec);
    }
}

/// A root-created node beside one admitted launch spec. The host node keeps
/// its own permissions. Dropping this backing name does not unmount the jail.
struct KvmNode(PathBuf);

impl KvmNode {
    fn create(
        admission: &dyn allocation::Reservations,
        spec: &Path,
        uid: u32,
    ) -> Result<Self, String> {
        let host = fs::symlink_metadata(accounts::KVM_DEVICE).map_err(|e| {
            request_message(
                admission,
                format_args!("sandbox KVM requires /dev/kvm: {e}"),
            )
        })?;
        if !host.file_type().is_char_device()
            || host.rdev() != accounts::KVM_RDEV
            || (host.uid(), host.gid(), host.mode() & 0o7777) != (0, primary_account::UID, 0o660)
        {
            return Err(request_message(
                admission,
                format_args!("sandbox KVM requires the desktop KVM device and permissions"),
            ));
        }
        let source = spec.as_os_str().as_bytes();
        let suffix = accounts::KVM_SPEC_SUFFIX.as_bytes();
        let count = source
            .len()
            .checked_add(suffix.len())
            .ok_or_else(String::new)?;
        let mut bytes = allocation::with_capacity_in(admission, count).map_err(refused)?;
        allocation::extend_from_slice_in(admission, &mut bytes, source).map_err(refused)?;
        allocation::extend_from_slice_in(admission, &mut bytes, suffix).map_err(refused)?;
        let path = PathBuf::from(OsString::from_vec(bytes));
        // The adjacent spec established the enclosing root-owned directory.
        // mknod refuses an existing name, so only a successful create is ours.
        let status = Command::new("/bin/mknod")
            .env_clear()
            .args(["-m", "0600"])
            .arg(&path)
            .args(["c", "10", "232"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .map_err(|e| {
                request_message(admission, format_args!("create the sandbox KVM node: {e}"))
            })?;
        if !status.success() {
            return Err(request_message(
                admission,
                format_args!("create the sandbox KVM node: {status}"),
            ));
        }
        let node = Self(path);
        std::os::unix::fs::lchown(&node.0, Some(uid), Some(uid)).map_err(|e| {
            request_message(admission, format_args!("assign the sandbox KVM node: {e}"))
        })?;
        Ok(node)
    }
}

impl Drop for KvmNode {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.0) {
            log(format_args!("remove sandbox KVM node: {error}"));
        }
    }
}

/// What root does for each verb: `Root` on a running system, a stand-in
/// in the tests.
trait Serve {
    /// Admits and prepares a sandbox's launch before its answer.
    fn prepare(&self, name: &str, launch: &Launch, id: u64) -> Result<Prepared, String>;
    /// Admits and prepares a workspace slot's instance before its answer.
    fn instance(
        &self,
        slot: &str,
        instance: &Instance,
        id: u64,
    ) -> Result<Prepared, Cow<'static, str>>;
    /// Runs a prepared launch with `stream` as the jail's channel and
    /// waits for it, returning what td-jail last said.
    fn run(&self, stream: UnixStream, prepared: &Prepared) -> Result<(ExitStatus, String), String>;
    /// Gives back what a prepared launch held once it has ended, `failed`
    /// or not: a workspace instance's plan, whose views no other running
    /// launch names are released.
    fn release(&self, prepared: &Prepared, failed: bool);
    /// Whether a deletion marked the sandbox's or slot's home.
    fn deleted(&self, kind: Kind, name: &str) -> Result<bool, String>;
    /// The sandbox's or slot's state, none without a ledger row.
    fn state(&self, kind: Kind, name: &str) -> Result<Option<State>, String>;
    fn create(&self, kind: Kind, name: &str) -> Result<u32, Cow<'static, str>>;
    fn delete(&self, kind: Kind, name: &str) -> Result<(), String>;
    /// The sandbox's account, which a listing names.
    fn account(&self, name: &str) -> Result<u32, String>;
    fn grants(&self, request: &grant_requests::Request) -> Result<Written, Failed>;
}

/// What the service keeps of workspace accounts while it runs: the plans
/// their running instances hold, by account and launch, whose union its
/// views are; which accounts td-firstboot prepared since it started; and
/// the turn creations take.
#[derive(Default)]
struct Instances {
    plans: Mutex<Plans>,
    prepared: Mutex<HashMap<u32, ()>>,
    creating: Mutex<()>,
}

/// Each account's running instances' plans, by launch id.
type Plans = HashMap<u32, Vec<(u64, Vec<Entry>)>>;

fn table_message(
    admission: &dyn allocation::Reservations,
    args: std::fmt::Arguments<'_>,
) -> Cow<'static, str> {
    if let Some(literal) = args.as_str() {
        return Cow::Borrowed(literal);
    }
    allocation::format_in(admission, args)
        .map(Cow::Owned)
        .unwrap_or(Cow::Borrowed("workspace is busy"))
}

impl Instances {
    fn plans(&self) -> std::sync::MutexGuard<'_, Plans> {
        self.plans.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn prepared(&self) -> std::sync::MutexGuard<'_, HashMap<u32, ()>> {
        self.prepared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Prepares the account `uid` through `prepare` unless it was prepared
    /// since the service started: once a boot, since its delegation lasts
    /// until shutdown, and again after `forget`. Preparation may run twice
    /// for two first launches at once, which is harmless.
    fn prepare_once(
        &self,
        admission: &dyn allocation::Reservations,
        uid: u32,
        prepare: impl FnOnce() -> Result<u32, String>,
    ) -> Result<(), Cow<'static, str>> {
        if self.prepared().contains_key(&uid) {
            return Ok(());
        }
        if prepare()? != uid {
            return Err(table_message(
                admission,
                format_args!("the workspace's account is not the ledger's"),
            ));
        }
        crate::hash_map::insert(admission, &mut self.prepared(), uid, ())
            .map_err(|_| Cow::Borrowed("out of memory"))?;
        Ok(())
    }

    /// The account `uid` is prepared again at its next launch: a creation
    /// or a deletion changed its home or its delegation.
    fn forget(&self, uid: u32) {
        self.prepared().remove(&uid);
    }

    /// Holds launch `id`'s `plan` among the account `uid`'s: refused when
    /// it names a directory a running instance holds in another role, so
    /// at another access or under another mount chain (a `repository`'s
    /// read-only hooks beside another's writable tree of them), or nested
    /// with one, or takes the account past `MAX_PLAN` views. Only one
    /// directory in one role is shared.
    fn hold(
        &self,
        admission: &dyn allocation::Reservations,
        uid: u32,
        id: u64,
        plan: &[Entry],
    ) -> Result<(), Cow<'static, str>> {
        let mut plans = self.plans();
        let held = plans.get(&uid).map_or(&[][..], Vec::as_slice);
        let all = || held.iter().flat_map(|(_, held)| held);
        // The account's views now: each directory held once.
        let mut views = all()
            .enumerate()
            .filter(|(at, directory)| !all().take(*at).any(|other| other == *directory))
            .count();
        for directory in plan {
            let mut shared = false;
            for other in all() {
                if other == directory {
                    shared = true;
                } else if workload_grants::overlapping(&other.path, &directory.path) {
                    return Err(table_message(
                        admission,
                        format_args!(
                            "a running instance of this workspace holds {} otherwise; end it first",
                            other.path
                        ),
                    ));
                }
            }
            if !shared {
                views = views.saturating_add(1);
            }
        }
        if views > MAX_PLAN {
            return Err(table_message(
                admission,
                format_args!(
                "this workspace's running instances would hold more than {MAX_PLAN} directories"
            ),
            ));
        }
        let mut directories = Vec::new();
        allocation::reserve_vec_exact(admission, &mut directories, plan.len())
            .map_err(|_| Cow::Borrowed("out of memory"))?;
        for entry in plan {
            let entry = Entry {
                role: entry.role,
                path: allocation::string_in(admission, &entry.path)
                    .map_err(|_| Cow::Borrowed("out of memory"))?,
            };
            allocation::push_in(admission, &mut directories, entry)
                .map_err(|_| Cow::Borrowed("out of memory"))?;
        }
        match plans.get_mut(&uid) {
            Some(held) => allocation::push_in(admission, held, (id, directories))
                .map_err(|_| Cow::Borrowed("out of memory")),
            None => {
                let mut held = Vec::new();
                allocation::push_in(admission, &mut held, (id, directories))
                    .map_err(|_| Cow::Borrowed("out of memory"))?;
                crate::hash_map::insert(admission, &mut plans, uid, held)
                    .map_err(|_| Cow::Borrowed("out of memory"))?;
                Ok(())
            }
        }
    }

    /// Takes launch `id`'s plan from the account `uid`'s.
    fn drop_plan(&self, uid: u32, id: u64) {
        let mut plans = self.plans();
        if let Some(held) = plans.get_mut(&uid) {
            held.retain(|(launch, _)| *launch != id);
            if held.is_empty() {
                plans.remove(&uid);
            }
        }
    }

    /// The directories the account `uid`'s running instances hold, each
    /// once at its role's access: what its views are published from.
    fn union(
        &self,
        admission: &dyn allocation::Reservations,
        uid: u32,
    ) -> Result<Vec<Directory>, String> {
        let plans = self.plans();
        let mut union: Vec<Directory> = Vec::new();
        for entry in plans
            .get(&uid)
            .into_iter()
            .flatten()
            .flat_map(|(_, held)| held)
        {
            if !union.iter().any(|directory| directory.path == entry.path) {
                let copy = Directory {
                    access: entry.role.access(),
                    path: allocation::string_in(admission, &entry.path).map_err(refused)?,
                };
                allocation::push_in(admission, &mut union, copy).map_err(refused)?;
            }
        }
        Ok(union)
    }
}

/// Root's own work, with what the service keeps of workspace accounts.
struct Root<'a> {
    admission: &'a dyn allocation::Reservations,
    cleanup: &'a dyn allocation::Reservations,
    instances: &'a Instances,
}

impl Root<'_> {
    /// Releases launch `id`'s hold on the workspace account `uid`'s views:
    /// they are published again from the plans its other running instances
    /// hold, so a view one of them names stays and the rest go. A failure
    /// leaves the views until the account's next launch or shutdown.
    fn release_views(&self, uid: u32, id: u64) {
        self.instances.drop_plan(uid, id);
        if let Err(why) = grant_views::publish_plan(self.cleanup, uid, || {
            self.instances.union(self.cleanup, uid)
        }) {
            log(format_args!(
                "release the views of tdw{uid}: {}",
                reason(&why)
            ));
        }
    }

    /// The instance's views published with its account's other running
    /// instances', each of its plan's directories required among them, and
    /// its spec written.
    fn launch_instance(&self, uid: u32, instance: &Instance, id: u64) -> Result<Prepared, String> {
        let manifest = grant_views::publish_plan(self.admission, uid, || {
            self.instances.union(self.admission, uid)
        })?;
        for entry in &instance.plan {
            if !manifest
                .views()
                .iter()
                .any(|view| view.path == entry.path && view.access == entry.role.access())
            {
                return Err(request_message(
                    self.admission,
                    format_args!(
                        "the plan's {} {} has no view: it is absent or not the human's own",
                        entry.role.as_str(),
                        entry.path
                    ),
                ));
            }
        }
        let human = primary_account::load()
            .map_err(|e| request_io(self.admission, e))?
            .persistent_home();
        let canonical = |path: &str| {
            fs::canonicalize(path)
                .map_err(|e| request_message(self.admission, format_args!("{path}: {e}")))
        };
        let mut scratch_storage = [0; 64];
        let scratch = allocation::format_into(
            &mut scratch_storage,
            format_args!("{}/{}/{uid}", accounts::DIRECTORY, accounts::SCRATCH),
        )
        .map_err(|_| String::new())?;
        let mut home_storage = [0; 64];
        let places = Places {
            home: home_path(Kind::Workspace, uid, &mut home_storage)?,
            scratch: Path::new(scratch),
            human: &human,
        };
        let text = instance_spec(
            self.admission,
            instance,
            &canonical(AGENT)?,
            &canonical(TXT)?,
            &places,
        )?;
        let command = copied(self.admission, &instance.arguments)?;
        let spec = specs().write(self.admission, uid, id, &text)?;
        Ok(Prepared {
            uid,
            spec,
            relay: None,
            command,
            held: Some(id),
            _kvm: None,
        })
    }
}

impl Serve for Root<'_> {
    /// The sandbox must hold a ledger row, which this never adds;
    /// td-firstboot prepares that row's account again under its lock,
    /// refusing when the row is gone; a named runtime must be installed;
    /// its views are published and its spec written with the network its
    /// grant row names. All of it before the answer, so the requester
    /// hears what refused it.
    fn prepare(&self, name: &str, launch: &Launch, id: u64) -> Result<Prepared, String> {
        let uid = account_uid(self.admission, &accounts::load()?, Kind::Sandbox, name)?;
        require_runtime(
            self.admission,
            Path::new(flathub_app::RUNTIME_STORE),
            launch.runtime,
        )?;
        let prepared = application::admit(
            self.admission,
            &application::PREPARE_SANDBOX,
            primary_account::UID,
            name,
        )?;
        if prepared != uid {
            return Err(request_message(
                self.admission,
                "the sandbox's account is not the ledger's",
            ));
        }
        let table = grant_views::publish(self.admission, Kind::Sandbox, name, uid)?;
        let network = table.network(Kind::Sandbox, name);
        let entry = fs::canonicalize(ENTRY)
            .map_err(|e| request_message(self.admission, format_args!("{ENTRY}: {e}")))?;
        let command = launch.words(self.admission)?;
        let mut home_storage = [0; 64];
        let home = home_path(Kind::Sandbox, uid, &mut home_storage)?;
        let mut text = spec_text(
            self.admission,
            network,
            launch.runtime,
            &entry,
            home,
            launch.personal_home_path,
        )?;
        if launch.kvm {
            allocation::push_str_in(self.admission, &mut text, "device=kvm\n").map_err(refused)?;
        }
        launch
            .mounts
            .encode_into(self.admission, "mount=", &mut text)
            .map_err(|e| request_io(self.admission, e))?;
        let relay = Some((
            launch.mode,
            allocation::string_in(self.admission, &launch.term).map_err(refused)?,
        ));
        let spec = specs().write(self.admission, uid, id, &text)?;
        let mut prepared = Prepared {
            uid,
            spec,
            relay,
            command,
            held: None,
            _kvm: None,
        };
        if launch.kvm {
            prepared._kvm = Some(KvmNode::create(self.admission, &prepared.spec, uid)?);
        }
        Ok(prepared)
    }

    /// The slot must hold a workspace ledger row, which this never adds; a
    /// named runtime must be installed; td-firstboot prepares the account
    /// once a boot (`Instances::prepare_once`); the plan is held among its
    /// account's, its views published and its spec written. All of it
    /// before the answer, so the requester hears what refused it; a
    /// refusal after the plan is held gives it back.
    fn instance(
        &self,
        slot: &str,
        instance: &Instance,
        id: u64,
    ) -> Result<Prepared, Cow<'static, str>> {
        let uid = account_uid(self.admission, &accounts::load()?, Kind::Workspace, slot)?;
        require_runtime(
            self.admission,
            Path::new(flathub_app::RUNTIME_STORE),
            instance.runtime,
        )?;
        self.instances.prepare_once(self.admission, uid, || {
            application::admit(
                self.admission,
                &application::PREPARE_WORKSPACE,
                primary_account::UID,
                slot,
            )
        })?;
        self.instances
            .hold(self.admission, uid, id, &instance.plan)?;
        // Given back on any refusal, and on a panic, until it is prepared.
        let hold = PlanHold {
            root: self,
            uid,
            id,
        };
        let launched = self.launch_instance(uid, instance, id)?;
        std::mem::forget(hold);
        Ok(launched)
    }

    /// This thread lives until the jail ends. A workspace connection is
    /// retained for the independent disconnect check; sandbox relays own
    /// their lifetime. The last helper diagnostic comes back bounded.
    fn run(&self, stream: UnixStream, prepared: &Prepared) -> Result<(ExitStatus, String), String> {
        let monitor = if prepared.held.is_some() {
            Some(
                stream
                    .try_clone()
                    .map_err(|e| request_io(self.admission, e))?,
            )
        } else {
            None
        };
        let input = stream
            .try_clone()
            .map_err(|e| request_io(self.admission, e))?;
        let (mut said, said_end) = UnixStream::pair().map_err(|e| request_io(self.admission, e))?;
        let relay = prepared
            .relay
            .as_ref()
            .map(|(mode, term)| (*mode, term.as_str()));
        let mut command = helper(
            prepared.uid,
            std::process::id(),
            &prepared.spec,
            relay,
            &prepared.command,
        );
        command
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::from(OwnedFd::from(input)))
            .stdout(Stdio::from(OwnedFd::from(stream)))
            .stderr(Stdio::from(OwnedFd::from(said_end)));
        let child = command.spawn();
        drop(command);
        let mut child = child.map_err(|e| {
            request_message(
                self.admission,
                format_args!("start the workspace helper: {e}"),
            )
        })?;
        if let Some(monitor) = monitor {
            return supervise_instance(self.admission, &mut child, &monitor, &mut said);
        }
        let mut tail = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            match said.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => stderr_tail::push(&mut tail, buffer.get(..count).unwrap_or_default()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let status = child.wait().map_err(|e| request_io(self.admission, e))?;
        Ok((status, stderr_tail::last_line(&tail).unwrap_or_default()))
    }

    /// A failed instance has its account prepared again at the next: what
    /// failed may be the account's own home or scratch tree, which its
    /// tools can change and a preparation restores.
    fn release(&self, prepared: &Prepared, failed: bool) {
        if let Some(id) = prepared.held {
            self.release_views(prepared.uid, id);
            if failed {
                self.instances.forget(prepared.uid);
            }
        }
    }

    fn deleted(&self, kind: Kind, name: &str) -> Result<bool, String> {
        match accounts::load()?.uid_of(kind, name) {
            Some(uid) => marked(self.admission, home_path(kind, uid, &mut [0; 64])?, uid, 0),
            None => Ok(false),
        }
    }

    /// A workspace slot is held, too, while its scratch tree holds anything
    /// or its delegation a process: a conversation that ended without its
    /// slot's deletion left them, and the next must not inherit them.
    fn state(&self, kind: Kind, name: &str) -> Result<Option<State>, String> {
        let Some(uid) = accounts::load()?.uid_of(kind, name) else {
            return Ok(None);
        };
        let mut storage = [0; 64];
        let home = home_path(kind, uid, &mut storage)?;
        let mut state = files_state(self.admission, Path::new(accounts::DIRECTORY), home, uid, 0)?;
        state.held = state.held
            || grant_views::read_table()?.holds_any(kind, name)
            || (kind == Kind::Workspace
                && delegation_of(self.admission, Path::new(CGROUPS), uid)?
                    .map(|directory| populated(self.admission, &directory))
                    .transpose()?
                    .unwrap_or(false));
        Ok(Some(state))
    }

    fn create(&self, kind: Kind, name: &str) -> Result<u32, Cow<'static, str>> {
        let allocate = match kind {
            Kind::Workspace => &application::ALLOCATE_WORKSPACE,
            _ => &application::ALLOCATE_SANDBOX,
        };
        create(
            &self.instances.creating,
            || self.state(kind, name),
            || application::admit(self.admission, allocate, primary_account::UID, name),
            |uid| unmark(self.admission, home_path(kind, uid, &mut [0; 64])?, uid, 0),
            |uid| self.instances.forget(uid),
        )
    }

    fn delete(&self, kind: Kind, name: &str) -> Result<(), String> {
        let prepare = match kind {
            Kind::Workspace => &application::PREPARE_WORKSPACE,
            _ => &application::PREPARE_SANDBOX,
        };
        delete(
            kind,
            name,
            self.admission,
            || Ok(accounts::load()?.uid_of(kind, name)),
            |uid| {
                self.instances.forget(uid);
                end_processes(self.admission, Path::new(CGROUPS), uid, STOP_DEADLINE)
            },
            |clear| self.grants(clear),
            || application::admit(self.admission, prepare, primary_account::UID, name),
            |uid| empty_as(self.admission, uid),
            |uid| mark_deleted(self.admission, home_path(kind, uid, &mut [0; 64])?, uid, 0),
        )
    }

    fn account(&self, name: &str) -> Result<u32, String> {
        account_uid(self.admission, &accounts::load()?, Kind::Sandbox, name)
    }

    fn grants(&self, request: &grant_requests::Request) -> Result<Written, Failed> {
        grant_requests::perform(self.admission, primary_account::UID, request)
    }
}

/// A retained socket observes the client's write-half closing even with
/// unread bytes queued. No root reader consumes the tool-host protocol.
fn supervise_instance(
    admission: &dyn allocation::Reservations,
    child: &mut std::process::Child,
    monitor: &UnixStream,
    stderr: &mut UnixStream,
) -> Result<(ExitStatus, String), String> {
    struct Ending<'a>(&'a mut std::process::Child);
    impl Drop for Ending<'_> {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let ending = Ending(child);
    stderr
        .set_nonblocking(true)
        .map_err(|e| request_io(admission, e))?;
    let mut tail = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        // A diagnostic flood cannot starve the lifetime check.
        for _ in 0..16 {
            match stderr.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => stderr_tail::push(&mut tail, buffer.get(..n).unwrap_or_default()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if let Some(status) = ending.0.try_wait().map_err(|e| request_io(admission, e))? {
            return Ok((status, stderr_tail::last_line(&tail).unwrap_or_default()));
        }
        if !crate::sys::channel_open(monitor).map_err(|e| request_io(admission, e))? {
            ending.0.kill().map_err(|e| request_io(admission, e))?;
            let status = ending.0.wait().map_err(|e| request_io(admission, e))?;
            return Ok((status, stderr_tail::last_line(&tail).unwrap_or_default()));
        }
        std::thread::sleep(STOP_POLL);
    }
}

/// Creates the sandbox whose state root found (`state`), never over one
/// that holds files or grants: that is refused as `exists`, for the human
/// to adopt or delete. Otherwise td-firstboot allocates its account, or
/// returns the one the ledger holds, preparing its home (`allocate`), and
/// a deletion's mark is taken from it (`unmark`): a deleted sandbox or
/// slot, its home empty and its rows cleared, is created again fresh, and
/// its account is prepared again at its next launch (`forget`).
///
/// One creation runs at a time (`creating`), from its look at the slot to
/// the mark's removal: with the ledger full, another's allocation may give
/// a marked sandbox's row away, which this one may have just found.
fn create(
    creating: &Mutex<()>,
    state: impl FnOnce() -> Result<Option<State>, String>,
    allocate: impl FnOnce() -> Result<u32, String>,
    unmark: impl FnOnce(u32) -> Result<(), String>,
    forget: impl FnOnce(u32),
) -> Result<u32, Cow<'static, str>> {
    let _one = creating.lock().unwrap_or_else(PoisonError::into_inner);
    let state = state()?;
    if state.is_some_and(|state| state.held) {
        return Err(Cow::Borrowed(EXISTS));
    }
    let uid = allocate()?;
    if state.is_some_and(|state| state.uid != uid) {
        return Err(Cow::Borrowed("the account is not the ledger's"));
    }
    forget(uid);
    unmark(uid)?;
    Ok(uid)
}

/// Deletes the `kind` account `name`. When the ledger holds its account
/// (`account`), every process of its delegation is ended first (`stop`),
/// so nothing it left running writes what follows, and it is prepared
/// again at its next launch. Every grant row its name holds is cleared
/// through the table's writer (`clear`); then td-firstboot prepares the
/// account again (`prepare`), restoring its home's mode and its
/// delegation, the account itself empties its home and scratch tree
/// (`empty`), and root marks the emptied home deleted (`mark`), which
/// refuses its launches and grant changes until it is created again. The
/// ledger row stays, and so does the uid. A refusal that came before
/// `empty` says so (`UNTOUCHED`).
#[allow(clippy::too_many_arguments)]
fn delete(
    kind: Kind,
    name: &str,
    admission: &dyn allocation::Reservations,
    account: impl FnOnce() -> Result<Option<u32>, String>,
    stop: impl FnOnce(u32) -> Result<(), String>,
    clear: impl FnOnce(&grant_requests::Request) -> Result<Written, Failed>,
    prepare: impl FnOnce() -> Result<u32, String>,
    empty: impl FnOnce(u32) -> Result<(), String>,
    mark: impl FnOnce(u32) -> Result<(), String>,
) -> Result<(), String> {
    let before = || {
        let account = account()?;
        let request = grant_requests::Request {
            verb: grant_requests::Verb::Clear,
            kind,
            name: allocation::string_in(admission, name).map_err(refused)?,
        };
        if let Some(uid) = account {
            stop(uid)?;
        }
        match clear(&request) {
            Ok(Written::Cleared(count)) => log(format_args!(
                "{} {name}: deleting; {count} grant rows revoked",
                kind.as_str()
            )),
            Ok(_) => {
                return Err(request_message(
                    admission,
                    "the grant table's writer answered a clear amiss",
                ))
            }
            Err(failed) => return Err(failure(admission, failed)),
        }
        if let Some(uid) = account {
            if prepare()? != uid {
                return Err(request_message(
                    admission,
                    "the account is not the ledger's",
                ));
            }
        }
        Ok(account)
    };
    let Some(uid) = before().map_err(|why| untouched(admission, &why))? else {
        return Ok(());
    };
    empty(uid)?;
    mark(uid)
}

/// Has the account `uid` empty its own home, and its scratch tree's
/// directories when it has one, and waits for it: its emptying ends when
/// the trees it owns do. Its deletion ended every process of its
/// delegation first, a workspace's background jobs among them.
fn empty_as(admission: &dyn allocation::Reservations, uid: u32) -> Result<(), String> {
    let mut command = emptier(uid);
    command
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    let (status, mut said) = stderr_tail::status(&mut command).map_err(|e| {
        request_message(
            admission,
            format_args!("start the account's emptying of its home: {e}"),
        )
    })?;
    if !status.success() {
        return Err(request_message(
            admission,
            format_args!(
                "the account could not empty its home: {status}{}",
                said.said()
            ),
        ));
    }
    Ok(())
}

/// A writer failure as the requester reads it: its refusal, or root's
/// failure, logged, named only by the log.
fn failure(admission: &dyn allocation::Reservations, failed: Failed) -> String {
    match failed {
        Failed::Refused(reason) if reason == workload_grants::BUSY => reason,
        Failed::Refused(reason) => request_message(
            admission,
            format_args!(
                "{FINAL}{}",
                grant_requests::refusal_text(&reason, &mut [0; crate::software::REASON_BYTES])
            ),
        ),
        Failed::Root(why) => {
            log(format_args!("grant table writer: {why}"));
            request_message(
                admission,
                format_args!("the grant table's writer failed; see {LOG}"),
            )
        }
    }
}

/// Writes one line to root's log, formatting it into nothing of its own.
fn log(line: fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr().lock(), "td-authd: {line}");
}

/// Which sandboxes and workspace slots have launches running, grant reads
/// or changes under way, or a creation or deletion: a creation or deletion
/// runs alone on its sandbox or slot, since it reads or empties the home
/// and the rows. Each is keyed by its kind and name, so a sandbox and a
/// slot of one name are apart. Beside them, what the service keeps of
/// workspace accounts.
#[derive(Default)]
struct Active {
    busy: Mutex<Busy>,
    instances: Instances,
}

#[derive(Default)]
struct Busy {
    launches: HashMap<String, usize>,
    changes: HashMap<String, usize>,
    exclusive: HashMap<String, ()>,
    /// Every sandbox's launches together, at most `MAX_LAUNCHES`.
    running: usize,
    /// Every workspace slot's instances together, at most
    /// `MAX_INSTANCES`.
    instances: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
    Launch,
    Instance,
    Change,
    Exclusive,
}

/// A request's hold on its sandbox or slot, given back when dropped.
struct Claim<'a> {
    active: &'a Active,
    key: String,
    hold: Hold,
}

impl Active {
    fn busy(&self) -> std::sync::MutexGuard<'_, Busy> {
        self.busy.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What `verb` on the `kind` account `name` may do now: nothing while
    /// it is being created or deleted; a creation or deletion only while no
    /// launch, grant read or change of it runs; a sandbox's launch only
    /// while fewer than `MAX_LAUNCHES` run in all, and a slot's instance
    /// only while fewer than `MAX_INSTANCES` run in all and
    /// `MAX_SLOT_INSTANCES` in the slot.
    fn claim(
        &self,
        admission: &dyn allocation::Reservations,
        kind: Kind,
        name: &str,
        verb: &Verb,
    ) -> Result<Claim<'_>, Cow<'static, str>> {
        // The claim's own key first: past this point a hold is recorded,
        // and only the claim gives it back.
        let key = allocation::format_in(admission, format_args!("{} {name}", kind.as_str()))
            .map_err(|_| Cow::Borrowed("out of memory"))?;
        let what = kind.as_str();
        let mut busy = self.busy();
        if busy.exclusive.contains_key(&key) {
            return Err(table_message(
                admission,
                format_args!("{what} {name} is being created or deleted"),
            ));
        }
        let hold = match verb {
            Verb::Launch(_) => Hold::Launch,
            Verb::Instance(_) => Hold::Instance,
            Verb::Create | Verb::Delete => Hold::Exclusive,
            Verb::Status | Verb::Grants(_) => Hold::Change,
        };
        match hold {
            Hold::Exclusive => {
                if busy.launches.contains_key(&key) {
                    return Err(table_message(
                        admission,
                        format_args!(
                        "a shell, command or instance of {what} {name} is running; end it first"
                    ),
                    ));
                }
                if busy.changes.contains_key(&key) {
                    return Err(table_message(
                        admission,
                        format_args!("{what} {name}'s grants are being read or changed; try again"),
                    ));
                }
                crate::hash_map::insert(
                    admission,
                    &mut busy.exclusive,
                    allocation::string_in(admission, &key)
                        .map_err(|_| Cow::Borrowed("out of memory"))?,
                    (),
                )
                .map_err(|_| Cow::Borrowed("out of memory"))?;
            }
            Hold::Launch => {
                if busy.running >= MAX_LAUNCHES {
                    return Err(table_message(
                        admission,
                        format_args!("too many sandbox shells and commands are running"),
                    ));
                }
                count_up(admission, &mut busy.launches, &key)?;
                busy.running = busy.running.saturating_add(1);
            }
            Hold::Instance => {
                if busy.instances >= MAX_INSTANCES {
                    return Err(table_message(
                        admission,
                        format_args!("too many workspace instances are running"),
                    ));
                }
                if busy
                    .launches
                    .get(&key)
                    .is_some_and(|count| *count >= MAX_SLOT_INSTANCES)
                {
                    return Err(table_message(
                        admission,
                        format_args!("too many instances of workspace {name} are running"),
                    ));
                }
                count_up(admission, &mut busy.launches, &key)?;
                busy.instances = busy.instances.saturating_add(1);
            }
            Hold::Change => count_up(admission, &mut busy.changes, &key)?,
        }
        Ok(Claim {
            active: self,
            key,
            hold,
        })
    }
}

/// One more hold of `name` in `counts`, its first one added in fallibly
/// grown storage.
fn count_up(
    admission: &dyn allocation::Reservations,
    counts: &mut HashMap<String, usize>,
    name: &str,
) -> Result<(), Cow<'static, str>> {
    match counts.get_mut(name) {
        Some(count) => *count = count.saturating_add(1),
        None => {
            crate::hash_map::insert(
                admission,
                counts,
                allocation::string_in(admission, name)
                    .map_err(|_| Cow::Borrowed("out of memory"))?,
                1,
            )
            .map_err(|_| Cow::Borrowed("out of memory"))?;
        }
    }
    Ok(())
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let mut busy = self.active.busy();
        let counts = match self.hold {
            Hold::Exclusive => {
                busy.exclusive.remove(&self.key);
                return;
            }
            Hold::Launch => {
                busy.running = busy.running.saturating_sub(1);
                &mut busy.launches
            }
            Hold::Instance => {
                busy.instances = busy.instances.saturating_sub(1);
                &mut busy.launches
            }
            Hold::Change => &mut busy.changes,
        };
        if let Some(count) = counts.get_mut(&self.key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.key);
            }
        }
    }
}

/// The answer to a verb other than a launch: `ok` and what it found or
/// did, or a refusal. A fixed answer is static, so no allocation can
/// refuse it after the change it reports.
fn answer(
    admission: &dyn allocation::Reservations,
    request: &Request,
    serve: &impl Serve,
) -> Result<Cow<'static, str>, Cow<'static, str>> {
    let (kind, name) = (request.kind, &request.name);
    match &request.verb {
        Verb::Launch(_) | Verb::Instance(_) => {
            Err(Cow::Borrowed("a launch is answered by its start"))
        }
        Verb::Create => {
            let mut reply = String::new();
            allocation::reserve_string_in(admission, &mut reply, "ok 4294967295\n".len())
                .map_err(refused)?;
            let uid = serve.create(kind, name)?;
            allocation::write_fmt_in(admission, &mut reply, format_args!("ok {uid}\n"))
                .map_err(|_| String::new())?;
            Ok(Cow::Owned(reply))
        }
        Verb::Delete => serve
            .delete(kind, name)
            .map(|()| Cow::Borrowed("ok\n"))
            .map_err(Cow::Owned),
        Verb::Status => serve
            .state(kind, name)
            .and_then(|state| match state {
                None => Ok(Cow::Borrowed("ok absent\n")),
                Some(State {
                    uid, held: true, ..
                }) => request_text(admission, format_args!("ok held {uid}\n")).map(Cow::Owned),
                Some(State { uid, .. }) => {
                    request_text(admission, format_args!("ok free {uid}\n")).map(Cow::Owned)
                }
            })
            .map_err(Cow::Owned),
        Verb::Grants(verb) => {
            let account = match verb {
                grant_requests::Verb::List { .. } => Some(serve.account(name)?),
                _ => {
                    refuse_deleted(kind, name, serve)?;
                    None
                }
            };
            {
                let request = grant_requests::Request {
                    verb: verb.copy(admission)?,
                    kind: Kind::Sandbox,
                    name: allocation::string_in(admission, name).map_err(refused)?,
                };
                serve
                    .grants(&request)
                    .map_err(|failed| failure(admission, failed))
                    .and_then(|written| grant_text(admission, account, written))
                    .map_err(Cow::Owned)
            }
        }
    }
}

/// A deleted sandbox or slot takes no launch and no grant change until it
/// is created again.
fn refuse_deleted(kind: Kind, name: &str, serve: &impl Serve) -> Result<(), Cow<'static, str>> {
    if serve.deleted(kind, name)? {
        return Err(Cow::Borrowed(DELETED));
    }
    Ok(())
}

/// A workspace instance's plan, held until `launch_instance` prepared
/// it: dropped, as on a refusal or a panic, it is given back.
struct PlanHold<'a> {
    root: &'a Root<'a>,
    uid: u32,
    id: u64,
}

impl Drop for PlanHold<'_> {
    fn drop(&mut self) {
        self.root.release_views(self.uid, self.id);
    }
}

/// A prepared launch, given back when dropped, after its run or on a
/// panic: its hold released and its spec removed.
struct Launched<'a, S: Serve> {
    serve: &'a S,
    prepared: Prepared,
    failed: bool,
}

impl<S: Serve> Drop for Launched<'_, S> {
    fn drop(&mut self) {
        self.serve.release(&self.prepared, self.failed);
    }
}

/// What the writer said, as the intake answers it: a listing as `ok UID
/// NETWORK COUNT` and one `ACCESS<TAB>PATH` line per row, a change as `ok`
/// and what it did, static.
fn grant_text(
    admission: &dyn allocation::Reservations,
    account: Option<u32>,
    written: Written,
) -> Result<Cow<'static, str>, String> {
    match (account, written) {
        (
            Some(uid),
            Written::Listed {
                network: Some(network),
                total,
                mut rows,
            },
        ) => {
            let mut header = [0; 40];
            let header = allocation::format_into(
                &mut header,
                format_args!("ok {uid} {} {total}\n", network.as_str()),
            )
            .map_err(|_| String::new())?;
            allocation::reserve_string_in(admission, &mut rows, header.len()).map_err(refused)?;
            rows.insert_str(0, header);
            Ok(Cow::Owned(rows))
        }
        (None, Written::Changed(outcome)) => match outcome {
            0 => Ok(Cow::Borrowed("ok added\n")),
            1 => Ok(Cow::Borrowed("ok changed\n")),
            2 => Ok(Cow::Borrowed("ok unchanged\n")),
            3 => Ok(Cow::Borrowed("ok revoked\n")),
            _ => Err(request_message(
                admission,
                "the grant table's writer answered amiss",
            )),
        },
        _ => Err(request_message(
            admission,
            "the grant table's writer answered amiss",
        )),
    }
}

/// One connection, start to end. A launch is admitted and prepared, then
/// answered `ok` and run: a refusal before the answer goes to the
/// requester and the log; what happens after it, the launch's end or a
/// failure of placement, of `workspace-exec` or of td-jail, reaches only
/// the log, and the requester sees the connection close. The spec goes
/// either way, and a workspace instance's hold on its views once it has
/// ended. Any other verb is answered once.
fn handle(
    admission: &dyn allocation::Reservations,
    mut stream: UnixStream,
    id: u64,
    active: &Active,
    serve: &impl Serve,
) {
    let request = match read_request(admission, &mut stream) {
        Ok(request) => request,
        Err(why) => {
            log(format_args!("{}", reason(&why)));
            refuse(&mut stream, &why);
            return;
        }
    };
    let (kind, name) = (request.kind, &request.name);
    // Declared before the claim so it drops after both the prepared
    // launch and the active claim. EOF then acknowledges their release,
    // not merely the helper's exit. The monitor still sees a peer's
    // write-half close through this retained endpoint.
    let _completion = if matches!(&request.verb, Verb::Instance(_)) {
        match stream.try_clone() {
            Ok(channel) => Some(channel),
            Err(error) => {
                let why = read_error(admission, error);
                log(format_args!("hold workspace completion: {why}"));
                refuse(&mut stream, &why);
                return;
            }
        }
    } else {
        None
    };
    let _claim = match active.claim(admission, kind, name, &request.verb) {
        Ok(claim) => claim,
        Err(why) => {
            // A refused deletion's took no file.
            let why = match &request.verb {
                Verb::Delete => Cow::Owned(untouched(admission, &why)),
                _ => why,
            };
            log(format_args!("{}", reason(&why)));
            refuse(&mut stream, &why);
            return;
        }
    };
    let prepared = match &request.verb {
        Verb::Launch(launch) => refuse_deleted(kind, name, serve)
            .and_then(|()| serve.prepare(name, launch, id).map_err(Cow::Owned)),
        Verb::Instance(instance) => {
            refuse_deleted(kind, name, serve).and_then(|()| serve.instance(name, instance, id))
        }
        _ => {
            match answer(admission, &request, serve) {
                Ok(text) => {
                    let _ = stream.write_all(text.as_bytes());
                }
                Err(why) => {
                    log(format_args!("{} {name}: {}", kind.as_str(), reason(&why)));
                    refuse(&mut stream, &why);
                }
            }
            return;
        }
    };
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(why) => {
            log(format_args!("{} {name}: {}", kind.as_str(), reason(&why)));
            refuse(&mut stream, &why);
            return;
        }
    };
    let mut launched = Launched {
        serve,
        prepared,
        failed: false,
    };
    if stream.write_all(STARTED).is_ok() {
        launched.failed = match serve.run(stream, &launched.prepared) {
            Ok((status, said)) => {
                log(format_args!(
                    "{} {name} launch as tdw{} ended: {status}; it said {said:?}",
                    kind.as_str(),
                    launched.prepared.uid
                ));
                !status.success()
            }
            Err(why) => {
                log(format_args!("{} {name}: {}", kind.as_str(), reason(&why)));
                true
            }
        };
    }
}

/// After a failed accept: retry at once when a signal interrupted it or
/// the peer gave up, and otherwise pause, longer for each failure in a row
/// (`failures`, this one included), up to `ACCEPT_PAUSE_MAX`. The service
/// never leaves over one, since every shell it launched would end with it.
fn accept_pause(kind: io::ErrorKind, failures: u32) -> Option<Duration> {
    match kind {
        io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted => None,
        _ => Some(
            ACCEPT_PAUSE
                .saturating_mul(1u32 << failures.saturating_sub(1).min(5))
                .min(ACCEPT_PAUSE_MAX),
        ),
    }
}

/// A connection's place among `MAX_REQUESTS`, given back when dropped.
struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn take(active: &Arc<AtomicUsize>) -> Option<Self> {
        active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |held| {
                (held < MAX_REQUESTS).then_some(held + 1)
            })
            .ok()
            .map(|_| Self(Arc::clone(active)))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The bound intake, unlinked when the service ends.
struct Intake {
    listener: UnixListener,
    identity: (u64, u64),
}

impl Intake {
    fn bind(admission: &dyn allocation::Reservations) -> Result<Self, String> {
        let parent = Path::new(WORKSPACE_INTAKE)
            .parent()
            .ok_or_else(|| request_message(admission, "the workspace intake has no parent"))?;
        ensure_parents(admission, Path::new(RUN), parent, (0, 0))?;
        let (listener, identity) =
            crate::deployment::bind_intake(WORKSPACE_INTAKE, primary_account::UID)?;
        let intake = Self { listener, identity };
        intake
            .listener
            .set_nonblocking(false)
            .map_err(|e| request_io(admission, e))?;
        Ok(intake)
    }
}

impl Drop for Intake {
    fn drop(&mut self) {
        crate::deployment::unlink_intake(WORKSPACE_INTAKE, self.identity);
    }
}

/// `workspace-serve`: root's service, run by td-svc. Each admitted
/// connection gets a thread of its own, which answers or launches and
/// waits; a peer other than the primary human, or one past
/// `MAX_REQUESTS`, sees the connection close or a refusal.
pub(crate) fn serve() -> Result<(), String> {
    crate::launch::require_operation_startup()?;
    let startup = allocation::Alloc::UNLIMITED;
    specs().prepare(&startup)?;
    let intake = Intake::bind(&startup)?;
    let slots = Arc::new(AtomicUsize::new(0));
    let active = Arc::new(Active::default());
    let launches = AtomicU64::new(0);
    let mut failures = 0u32;
    loop {
        let mut stream = match intake.listener.accept() {
            Ok((stream, _)) => {
                failures = 0;
                stream
            }
            Err(e) => {
                failures = failures.saturating_add(1);
                if let Some(pause) = accept_pause(e.kind(), failures) {
                    log(format_args!("accept a workspace request: {e}"));
                    std::thread::sleep(pause);
                }
                continue;
            }
        };
        if !admitted(crate::secret_sys::peer_uid(&stream)) {
            continue;
        }
        let Some(slot) = Slot::take(&slots) else {
            refuse(
                &mut stream,
                "too many workspace intake requests are running",
            );
            continue;
        };
        let id = launches.fetch_add(1, Ordering::Relaxed);
        let active = Arc::clone(&active);
        let started = std::thread::Builder::new()
            .name("workspace".into())
            .spawn(move || {
                let _slot = slot;
                // Teardown can outlive the request that spent its final reservation.
                let admission = allocation::Alloc::UNLIMITED;
                let cleanup = allocation::Alloc::UNLIMITED;
                let root = Root {
                    admission: &admission,
                    cleanup: &cleanup,
                    instances: &active.instances,
                };
                handle(&admission, stream, id, &active, &root);
            });
        if let Err(e) = started {
            log(format_args!("start a workspace request: {e}"));
        }
    }
}

#[cfg(test)]
#[path = "../tests/workspace.rs"]
mod tests;
