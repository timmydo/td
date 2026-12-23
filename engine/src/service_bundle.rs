//! The service bundle manifest (SERVICES.md, "The service manifest"): the
//! one file that says what a bundle asks of the machine. td-builder checks
//! it when it builds a bundle and td-admin when it installs one, so both
//! run this one parser and validator.
//!
//! `parse` admits what the manifest alone can decide: its syntax, names,
//! values and the references between its own stanzas, and every refusal
//! that needs no knowledge of a machine. `Manifest::admit` adds what does:
//! the image's interface version, accounts and runtime directories, and
//! the units and ports other installed bundles hold.
//!
//! The file uses only `core` and no other module, so target programs can
//! include it by path. Parsing borrows the manifest's bytes and fills the
//! caller's `Storage`; it allocates nothing, and its errors borrow the
//! manifest too.

use core::fmt;
use core::net::SocketAddr;
use core::ops::RangeInclusive;

/// The manifest interface this model implements: the format, and the
/// td-svc keys, td-login verbs and base units a bundle may rely on.
pub const INTERFACE: u32 = 1;
/// New service account uids come from here: above the human uids and
/// below the application range.
pub const SERVICE_UIDS: RangeInclusive<u32> = 50000..=59999;
/// The largest manifest, and its longest line.
pub const MAX_BYTES: usize = 64 * 1024;
pub const MAX_LINE: usize = 4096;
/// The most stanzas of each kind; `Storage` holds exactly these.
pub const MAX_ACCOUNTS: usize = 16;
pub const MAX_DIRECTORIES: usize = 32;
pub const MAX_UNITS: usize = 32;
/// The most words in one command or list.
pub const MAX_WORDS: usize = 64;
/// The most listeners one unit takes: td-svc passes them as stdin and
/// stdout.
pub const MAX_LISTEN: usize = 2;
/// The longest service, account, directory, config or program name.
pub const MAX_NAME: usize = 32;
/// The longest unit name, the service name and `-` included.
pub const MAX_UNIT_NAME: usize = 64;
/// Supervision deadlines, in whole seconds: at least one, at most an hour.
pub const MAX_SECONDS: u32 = 3600;
pub const DEFAULT_INSTALL_TIMEOUT: u32 = 300;
/// The base units a bundle unit may order itself after or require.
pub const BASE_DEPENDENCIES: &[&str] =
    &["hostname", "td-firstboot", "rootcheck", "netup", "network"];
/// The ports the base image listens on.
pub const BASE_PORTS: &[u16] = &[22];
/// td-login's credential switch, which wraps every unit and is implied.
pub const LOGIN: &str = "/bin/td-login";

const SERVICE_KEYS: &[&str] = &[
    "name",
    "interface",
    "state-version",
    "image-tools",
    "config",
    "backup",
    "restore",
    "install-timeout",
];
const ACCOUNT_KEYS: &[&str] = &["ssh"];
const DIRECTORY_KEYS: &[&str] = &["owner", "group", "mode"];
const UNIT_KEYS: &[&str] = &[
    "type",
    "account",
    "exec",
    "ready",
    "ready-timeout",
    "restart",
    "timeout",
    "after",
    "requires",
    "stop-timeout",
    "memory-max",
    "pids-max",
    "cpu-weight",
    "condition",
    "listen",
];
/// td-svc keys that belong to the image: the console, session activation
/// and handoff, a raw path condition, and the log and stop policy every
/// bundle unit shares (`/var/log/svc/<unit>.log`, `stop=leaf`).
const IMAGE_KEYS: &[&str] = &[
    "tty",
    "activate",
    "cgroup",
    "pair-exec",
    "console",
    "unless-exists",
    "condition-path",
    "log",
    "stop",
];
/// Directory mode bits refused: setuid, sticky, and group or other write.
const REFUSED_MODE_BITS: u16 = 0o5022;

/// A parsed, validated manifest. Only `parse` makes one.
#[derive(Clone, Copy, Debug)]
pub struct Manifest<'s, 'a> {
    service: Service<'a>,
    accounts: &'s [Account<'a>],
    directories: &'s [Directory<'a>],
    units: &'s [Unit<'a>],
}

/// The `[service]` stanza.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Service<'a> {
    pub name: &'a str,
    pub interface: u32,
    /// The layout of the service's durable state.
    pub state_version: u64,
    /// Absolute image executables the bundle runs, td-login aside.
    pub image_tools: Words<'a>,
    /// Operator-supplied files under `/var/opt/<service>/config/`.
    pub config: Words<'a>,
    pub backup: Option<Command<'a>>,
    pub restore: Option<Command<'a>>,
    pub install_timeout: u32,
    /// The first bundle program the manifest names, in file order.
    pub first_program: &'a str,
}

/// An `[account NAME]` stanza: a name only; td-admin allocates its uid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Account<'a> {
    pub name: &'a str,
    /// The config file holding its SSH keys, if it is an SSH entry point.
    pub ssh: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectoryKind {
    /// `[runtime-dir NAME]`, under `/run`.
    Runtime,
    /// `[state NAME]`, under `/var/opt/<service>/state/`.
    State,
}

/// A `[runtime-dir NAME]` or `[state NAME]` stanza.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Directory<'a> {
    pub kind: DirectoryKind,
    pub name: &'a str,
    pub owner: &'a str,
    pub group: Option<&'a str>,
    pub mode: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnitType {
    Oneshot,
    Daemon,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Restart {
    Always,
    OnFailure,
    Never,
}

/// A `[unit NAME]` stanza. An absent optional key keeps td-svc's default.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Unit<'a> {
    pub name: &'a str,
    pub kind: UnitType,
    /// One of the bundle's own accounts.
    pub account: &'a str,
    pub exec: Command<'a>,
    pub ready: Option<Command<'a>>,
    pub ready_timeout: Option<u32>,
    pub restart: Option<Restart>,
    pub timeout: Option<u32>,
    pub after: Names<'a>,
    pub requires: Names<'a>,
    pub stop_timeout: Option<u32>,
    pub memory_max: Option<u64>,
    pub pids_max: Option<u64>,
    pub cpu_weight: Option<u32>,
    /// The config file the unit waits for (`condition=config/NAME`).
    pub condition: Option<&'a str>,
    /// TCP listeners: the first becomes stdin, the second stdout.
    pub listen: [Option<SocketAddr>; MAX_LISTEN],
}

/// A validated space-separated list.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Words<'a>(&'a str);

impl<'a> Words<'a> {
    pub fn iter(&self) -> impl Iterator<Item = &'a str> {
        self.0.split_ascii_whitespace()
    }

    pub fn contains(&self, word: &str) -> bool {
        self.iter().any(|item| item == word)
    }
}

/// A validated comma-separated list of unit names, as td-svc writes them.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Names<'a>(&'a str);

impl<'a> Names<'a> {
    pub fn iter(&self) -> impl Iterator<Item = &'a str> {
        self.0
            .split(',')
            .map(|name| name.trim_matches(' '))
            .filter(|name| !name.is_empty())
    }
}

/// A bundle program, `bin/NAME` relative to the bundle root, and its
/// literal arguments.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Command<'a>(&'a str);

impl<'a> Command<'a> {
    pub fn program(&self) -> &'a str {
        self.0.split_ascii_whitespace().next().unwrap_or("")
    }

    pub fn arguments(&self) -> impl Iterator<Item = &'a str> {
        self.0.split_ascii_whitespace().skip(1)
    }
}

/// The installing machine, for `Manifest::admit`. "Held" means held by
/// another installed bundle: an update leaves out the service it replaces.
#[derive(Clone, Copy, Debug, Default)]
pub struct Machine<'m> {
    /// The highest interface the image supports (`/etc/td-service-interface`).
    pub interface: u32,
    /// Every user and group name the image's own tables hold, the primary
    /// account's and the admin and builder accounts included: a bundle
    /// account takes a group of its own name too.
    pub image_accounts: &'m [&'m str],
    pub held_accounts: &'m [&'m str],
    /// The base table's units and other bundles' units.
    pub held_units: &'m [&'m str],
    pub held_ports: &'m [u16],
    /// The names under `/run` the image uses and other bundles declare.
    pub held_runtime_dirs: &'m [&'m str],
}

/// Caller storage for one manifest's stanzas.
#[derive(Clone, Debug)]
pub struct Storage<'a> {
    accounts: [Account<'a>; MAX_ACCOUNTS],
    directories: [Directory<'a>; MAX_DIRECTORIES],
    units: [Unit<'a>; MAX_UNITS],
}

impl Storage<'_> {
    pub const fn new() -> Self {
        Storage {
            accounts: [Account::EMPTY; MAX_ACCOUNTS],
            directories: [Directory::EMPTY; MAX_DIRECTORIES],
            units: [Unit::EMPTY; MAX_UNITS],
        }
    }
}

impl Default for Storage<'_> {
    fn default() -> Self {
        Self::new()
    }
}

impl Account<'_> {
    const EMPTY: Self = Account {
        name: "",
        ssh: None,
    };
}

impl Directory<'_> {
    const EMPTY: Self = Directory {
        kind: DirectoryKind::Runtime,
        name: "",
        owner: "",
        group: None,
        mode: 0,
    };
}

impl Unit<'_> {
    const EMPTY: Self = Unit {
        name: "",
        kind: UnitType::Oneshot,
        account: "",
        exec: Command(""),
        ready: None,
        ready_timeout: None,
        restart: None,
        timeout: None,
        after: Names(""),
        requires: Names(""),
        stop_timeout: None,
        memory_max: None,
        pids_max: None,
        cpu_weight: None,
        condition: None,
        listen: [None; MAX_LISTEN],
    };
}

impl<'a> Unit<'a> {
    /// Every unit this one orders itself after or requires.
    pub fn dependencies(&self) -> impl Iterator<Item = &'a str> {
        self.after.iter().chain(self.requires.iter())
    }

    pub fn ports(&self) -> impl Iterator<Item = u16> + '_ {
        self.listen.iter().flatten().map(SocketAddr::port)
    }
}

/// A refusal, at the manifest line it concerns (0 for the whole manifest).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Error<'a> {
    pub line: u32,
    pub refusal: Refusal<'a>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal<'a> {
    TooLarge,
    LineTooLong,
    /// A byte outside printable ASCII and the line feed.
    Byte(u8),
    NotKeyValue,
    Header(&'a str),
    KeyOutsideStanza(&'a str),
    ServiceNotFirst,
    DuplicateService,
    NoService,
    /// A stanza of this kind after a later kind.
    OutOfOrder(&'a str),
    TooMany(&'a str),
    NoUnits,
    UnknownKey(&'a str),
    /// A td-svc key reserved to the image.
    ImageKey(&'a str),
    DuplicateKey(&'a str),
    EmptyValue(&'a str),
    MissingKey(&'a str),
    ServiceName(&'a str),
    Name(&'a str),
    UnitName(&'a str),
    /// A unit name that does not begin with the service name and `-`.
    UnitPrefix(&'a str),
    DuplicateName(&'a str),
    DuplicateWord(&'a str),
    TooManyWords,
    Interface(&'a str),
    InterfaceTooNew {
        declared: u32,
        supported: u32,
    },
    StateVersion(&'a str),
    Seconds(&'a str),
    Bytes(&'a str),
    Count(&'a str),
    Weight(&'a str),
    Type(&'a str),
    Restart(&'a str),
    Mode(&'a str),
    ModeBits(u16),
    /// An executable outside the bundle's `bin/`.
    Program(&'a str),
    /// A quote or backslash, which td-svc's argv splitter would interpret.
    Argument(&'a str),
    ImageTool(&'a str),
    ImpliedTool,
    BackupWithoutRestore,
    /// Root, or a name only the workload account ledger answers for.
    ReservedAccount(&'a str),
    ImageAccount(&'a str),
    HeldAccount(&'a str),
    UndeclaredAccount(&'a str),
    UndeclaredConfig(&'a str),
    Condition(&'a str),
    /// A key the unit's type cannot honour.
    NotForType(&'a str),
    ReadyTimeoutWithoutReady,
    Listen(&'a str),
    TooManyListeners,
    BasePort(u16),
    HeldPort(u16),
    DuplicatePort(u16),
    /// A dependency on neither a unit of this bundle nor an admitted base
    /// unit: another bundle's unit, or a base unit such as `bootsuccess`.
    Dependency(&'a str),
    UndeclaredUnit(&'a str),
    SelfDependency(&'a str),
    DependencyCycle(&'a str),
    HeldUnit(&'a str),
    HeldRuntimeDir(&'a str),
}

impl fmt::Display for Error<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line != 0 {
            write!(f, "line {}: ", self.line)?;
        }
        fmt::Display::fmt(&self.refusal, f)
    }
}

impl fmt::Display for Refusal<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::TooLarge => write!(f, "manifest exceeds {MAX_BYTES} bytes"),
            Self::LineTooLong => write!(f, "line exceeds {MAX_LINE} bytes"),
            Self::Byte(byte) => write!(f, "byte {byte:#04x} is not printable ASCII or a line feed"),
            Self::NotKeyValue => write!(f, "expected key=value or a [stanza] header"),
            Self::Header(text) => write!(
                f,
                "'{text}' is not [service], [account NAME], [runtime-dir NAME], \
                 [state NAME] or [unit NAME]"
            ),
            Self::KeyOutsideStanza(key) => write!(f, "'{key}' before any stanza"),
            Self::ServiceNotFirst => write!(f, "the [service] stanza must come first"),
            Self::DuplicateService => write!(f, "a second [service] stanza"),
            Self::NoService => write!(f, "no [service] stanza"),
            Self::OutOfOrder(kind) => write!(
                f,
                "[{kind}] out of order: account, then directory, then unit stanzas"
            ),
            Self::TooMany(kind) => write!(f, "too many [{kind}] stanzas"),
            Self::NoUnits => write!(f, "a bundle declares at least one unit"),
            Self::UnknownKey(key) => write!(f, "unknown key '{key}'"),
            Self::ImageKey(key) => write!(
                f,
                "{key}= belongs to the image; a bundle unit cannot set it"
            ),
            Self::DuplicateKey(key) => write!(f, "duplicate {key}="),
            Self::EmptyValue(key) => write!(f, "{key}= needs a value"),
            Self::MissingKey(key) => write!(f, "no {key}="),
            Self::ServiceName(name) => write!(
                f,
                "service name '{name}' must be 1 to {MAX_NAME} lowercase letters, digits \
                 and '-', starting with a letter"
            ),
            Self::Name(name) => write!(
                f,
                "name '{name}' must be 1 to {MAX_NAME} lowercase letters, digits and '-', \
                 starting with a letter"
            ),
            Self::UnitName(name) => write!(
                f,
                "unit name '{name}' must be at most {MAX_UNIT_NAME} lowercase letters, \
                 digits and '-'"
            ),
            Self::UnitPrefix(name) => write!(
                f,
                "unit name '{name}' must begin with the service name and '-'"
            ),
            Self::DuplicateName(name) => write!(f, "'{name}' is declared twice"),
            Self::DuplicateWord(word) => write!(f, "'{word}' is listed twice"),
            Self::TooManyWords => write!(f, "more than {MAX_WORDS} words"),
            Self::Interface(text) => {
                write!(f, "interface '{text}' is not a positive canonical integer")
            }
            Self::InterfaceTooNew {
                declared,
                supported,
            } => write!(
                f,
                "interface {declared} is newer than the supported {supported}"
            ),
            Self::StateVersion(text) => write!(
                f,
                "state-version '{text}' is not a non-negative canonical integer"
            ),
            Self::Seconds(text) => {
                write!(f, "'{text}' is not whole seconds from 1 to {MAX_SECONDS}")
            }
            Self::Bytes(text) => write!(
                f,
                "'{text}' is not a nonzero byte count with an optional K, M or G"
            ),
            Self::Count(text) => write!(f, "'{text}' is not a positive count"),
            Self::Weight(text) => write!(f, "cpu weight '{text}' is outside 1..=10000"),
            Self::Type(text) => write!(f, "unknown type '{text}' (oneshot, daemon)"),
            Self::Restart(text) => {
                write!(f, "unknown restart '{text}' (always, on-failure, never)")
            }
            Self::Mode(text) => write!(f, "mode '{text}' is not four octal digits"),
            Self::ModeBits(mode) => write!(
                f,
                "mode {mode:04o} sets setuid, sticky, group write or other write"
            ),
            Self::Program(text) => {
                write!(f, "'{text}' is not a program bin/NAME inside the bundle")
            }
            Self::Argument(text) => write!(
                f,
                "argument '{text}' holds a quote or backslash; arguments are literal words"
            ),
            Self::ImageTool(text) => {
                write!(
                    f,
                    "image tool '{text}' is not an image executable /bin/NAME"
                )
            }
            Self::ImpliedTool => write!(f, "{LOGIN} is implied and not listed"),
            Self::BackupWithoutRestore => {
                write!(
                    f,
                    "backup= and restore= are declared together or not at all"
                )
            }
            Self::ReservedAccount(name) => write!(
                f,
                "account '{name}' is root or a workload ledger account name"
            ),
            Self::ImageAccount(name) => {
                write!(f, "account '{name}' is named by the image's own tables")
            }
            Self::HeldAccount(name) => {
                write!(f, "account '{name}' belongs to another installed bundle")
            }
            Self::UndeclaredAccount(name) => {
                write!(f, "'{name}' is not one of this bundle's accounts")
            }
            Self::UndeclaredConfig(name) => {
                write!(f, "'{name}' is not a config file this bundle declares")
            }
            Self::Condition(text) => write!(
                f,
                "condition '{text}' is not config/NAME of a declared config file"
            ),
            Self::NotForType(key) => {
                write!(f, "{key}= does not apply to this unit's type")
            }
            Self::ReadyTimeoutWithoutReady => write!(f, "ready-timeout= without ready="),
            Self::Listen(text) => write!(
                f,
                "listen address '{text}' is not a canonical TCP ADDRESS:PORT"
            ),
            Self::TooManyListeners => write!(f, "more than {MAX_LISTEN} listen= addresses"),
            Self::BasePort(port) => write!(f, "port {port} belongs to the base image"),
            Self::HeldPort(port) => {
                write!(f, "port {port} is declared by another installed bundle")
            }
            Self::DuplicatePort(port) => {
                write!(f, "port {port} is declared twice in this bundle")
            }
            Self::Dependency(name) => write!(
                f,
                "'{name}' is neither this bundle's unit nor a base unit a bundle may name"
            ),
            Self::UndeclaredUnit(name) => write!(f, "unit '{name}' is not declared"),
            Self::SelfDependency(name) => write!(f, "unit '{name}' depends on itself"),
            Self::DependencyCycle(name) => {
                write!(f, "unit '{name}' depends on itself through other units")
            }
            Self::HeldUnit(name) => write!(
                f,
                "unit '{name}' is a base unit or another installed bundle's"
            ),
            Self::HeldRuntimeDir(name) => write!(
                f,
                "runtime directory '{name}' is the image's or another installed bundle's"
            ),
        }
    }
}

impl<'a> Error<'a> {
    fn at(line: u32, refusal: Refusal<'a>) -> Self {
        Error { line, refusal }
    }
}

/// Parse and validate a manifest into `storage`.
pub fn parse<'s, 'a>(
    text: &'a [u8],
    storage: &'s mut Storage<'a>,
) -> Result<Manifest<'s, 'a>, Error<'a>> {
    if text.len() > MAX_BYTES {
        return Err(Error::at(0, Refusal::TooLarge));
    }
    let mut line = 1u32;
    for &byte in text {
        if byte == b'\n' {
            line = line.saturating_add(1);
        } else if !(b' '..=b'~').contains(&byte) {
            return Err(Error::at(line, Refusal::Byte(byte)));
        }
    }
    let text = core::str::from_utf8(text).map_err(|_| Error::at(0, Refusal::Byte(0)))?;
    let mut parser = Parser {
        storage,
        service: Service::EMPTY,
        accounts: 0,
        directories: 0,
        units: 0,
        phase: Phase::Start,
        open: Open::None,
        seen: 0,
        header: 0,
    };
    for (index, raw) in text.split('\n').enumerate() {
        let line = u32::try_from(index).unwrap_or(u32::MAX).saturating_add(1);
        if raw.len() > MAX_LINE {
            return Err(Error::at(line, Refusal::LineTooLong));
        }
        parser.line(line, raw.trim_matches(' '))?;
    }
    parser.finish()
}

impl<'s, 'a> Manifest<'s, 'a> {
    pub fn service(&self) -> &Service<'a> {
        &self.service
    }

    pub fn accounts(&self) -> &'s [Account<'a>] {
        self.accounts
    }

    pub fn directories(&self) -> &'s [Directory<'a>] {
        self.directories
    }

    pub fn units(&self) -> &'s [Unit<'a>] {
        self.units
    }

    /// The login shell of an SSH entry account: the first bundle program
    /// the manifest names, reached through `current`.
    pub fn ssh_shell(&self) -> &'a str {
        self.service.first_program
    }

    /// Every bundle program a command names, `bin/NAME`, repeats included.
    pub fn programs(&self) -> impl Iterator<Item = &'a str> + 's {
        [self.service.backup, self.service.restore]
            .into_iter()
            .flatten()
            .chain(
                self.units
                    .iter()
                    .flat_map(|unit| core::iter::once(unit.exec).chain(unit.ready)),
            )
            .map(|command| command.program())
    }

    /// Refuse what the installing machine already holds.
    pub fn admit(&self, machine: &Machine<'_>) -> Result<(), Error<'a>> {
        if self.service.interface > machine.interface {
            return Err(Error::at(
                0,
                Refusal::InterfaceTooNew {
                    declared: self.service.interface,
                    supported: machine.interface,
                },
            ));
        }
        for account in self.accounts {
            if machine.image_accounts.contains(&account.name) {
                return Err(Error::at(0, Refusal::ImageAccount(account.name)));
            }
            if machine.held_accounts.contains(&account.name) {
                return Err(Error::at(0, Refusal::HeldAccount(account.name)));
            }
        }
        for directory in self.directories {
            if directory.kind == DirectoryKind::Runtime
                && machine.held_runtime_dirs.contains(&directory.name)
            {
                return Err(Error::at(0, Refusal::HeldRuntimeDir(directory.name)));
            }
        }
        for unit in self.units {
            if machine.held_units.contains(&unit.name) {
                return Err(Error::at(0, Refusal::HeldUnit(unit.name)));
            }
            if let Some(port) = unit.ports().find(|port| machine.held_ports.contains(port)) {
                return Err(Error::at(0, Refusal::HeldPort(port)));
            }
        }
        Ok(())
    }
}

impl Service<'_> {
    const EMPTY: Self = Service {
        name: "",
        interface: 0,
        state_version: 0,
        image_tools: Words(""),
        config: Words(""),
        backup: None,
        restore: None,
        install_timeout: DEFAULT_INSTALL_TIMEOUT,
        first_program: "",
    };
}

/// Stanza kinds in the order a manifest must give them.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
enum Phase {
    Start,
    Service,
    Accounts,
    Directories,
    Units,
}

#[derive(Clone, Copy, Debug)]
enum Open {
    None,
    Service,
    Account(usize),
    Directory(usize),
    Unit(usize),
}

struct Parser<'s, 'a> {
    storage: &'s mut Storage<'a>,
    service: Service<'a>,
    accounts: usize,
    directories: usize,
    units: usize,
    phase: Phase,
    open: Open,
    /// The open stanza's keys so far, a bit per index in its key list.
    seen: u32,
    header: u32,
}

impl<'s, 'a> Parser<'s, 'a> {
    fn line(&mut self, line: u32, text: &'a str) -> Result<(), Error<'a>> {
        if text.is_empty() || text.starts_with('#') {
            return Ok(());
        }
        if text.starts_with('[') {
            self.close()?;
            return self
                .open(line, text)
                .map_err(|refusal| Error::at(line, refusal));
        }
        let Some((key, value)) = text.split_once('=') else {
            return Err(Error::at(line, Refusal::NotKeyValue));
        };
        let (key, value) = (key.trim_matches(' '), value.trim_matches(' '));
        self.key(key, value)
            .map_err(|refusal| Error::at(line, refusal))
    }

    fn open(&mut self, line: u32, text: &'a str) -> Result<(), Refusal<'a>> {
        let inner = text
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .ok_or(Refusal::Header(text))?;
        let (kind, name) = match inner.split_once(' ') {
            Some((kind, name)) => (kind, Some(name)),
            None => (inner, None),
        };
        let phase = match (kind, name) {
            ("service", None) => Phase::Service,
            ("account", Some(_)) => Phase::Accounts,
            ("runtime-dir" | "state", Some(_)) => Phase::Directories,
            ("unit", Some(_)) => Phase::Units,
            _ => return Err(Refusal::Header(text)),
        };
        if phase == Phase::Service {
            if self.phase != Phase::Start {
                return Err(Refusal::DuplicateService);
            }
        } else if self.phase == Phase::Start {
            return Err(Refusal::ServiceNotFirst);
        } else if phase < self.phase {
            return Err(Refusal::OutOfOrder(kind));
        }
        self.phase = phase;
        self.seen = 0;
        self.header = line;
        let name = name.unwrap_or("");
        let storage = &mut *self.storage;
        self.open = match phase {
            Phase::Start | Phase::Service => Open::Service,
            Phase::Accounts => {
                account_name(name)?;
                let held = storage.accounts.get(..self.accounts).unwrap_or(&[]);
                if held.iter().any(|account| account.name == name) {
                    return Err(Refusal::DuplicateName(name));
                }
                let slot = storage
                    .accounts
                    .get_mut(self.accounts)
                    .ok_or(Refusal::TooMany(kind))?;
                *slot = Account {
                    name,
                    ..Account::EMPTY
                };
                self.accounts += 1;
                Open::Account(self.accounts - 1)
            }
            Phase::Directories => {
                let kind_of = if kind == "state" {
                    DirectoryKind::State
                } else {
                    DirectoryKind::Runtime
                };
                if !plain_name(name) {
                    return Err(Refusal::Name(name));
                }
                let held = storage.directories.get(..self.directories).unwrap_or(&[]);
                if held
                    .iter()
                    .any(|directory| directory.kind == kind_of && directory.name == name)
                {
                    return Err(Refusal::DuplicateName(name));
                }
                let slot = storage
                    .directories
                    .get_mut(self.directories)
                    .ok_or(Refusal::TooMany(kind))?;
                *slot = Directory {
                    kind: kind_of,
                    name,
                    ..Directory::EMPTY
                };
                self.directories += 1;
                Open::Directory(self.directories - 1)
            }
            Phase::Units => {
                unit_name(self.service.name, name)?;
                let held = storage.units.get(..self.units).unwrap_or(&[]);
                if held.iter().any(|unit| unit.name == name) {
                    return Err(Refusal::DuplicateName(name));
                }
                let slot = storage
                    .units
                    .get_mut(self.units)
                    .ok_or(Refusal::TooMany(kind))?;
                *slot = Unit {
                    name,
                    ..Unit::EMPTY
                };
                self.units += 1;
                Open::Unit(self.units - 1)
            }
        };
        Ok(())
    }

    /// Record `key` as seen in the open stanza, refusing a repeat.
    fn mark(&mut self, keys: &[&str], key: &'a str) -> Result<(), Refusal<'a>> {
        let bit = keys
            .iter()
            .position(|known| *known == key)
            .and_then(|index| 1u32.checked_shl(u32::try_from(index).ok()?));
        let Some(bit) = bit else {
            let unit = matches!(self.open, Open::Unit(_));
            return Err(if unit && IMAGE_KEYS.contains(&key) {
                Refusal::ImageKey(key)
            } else {
                Refusal::UnknownKey(key)
            });
        };
        if self.seen & bit != 0 {
            return Err(Refusal::DuplicateKey(key));
        }
        self.seen |= bit;
        Ok(())
    }

    fn saw(&self, keys: &[&str], key: &str) -> bool {
        keys.iter()
            .position(|known| *known == key)
            .and_then(|index| 1u32.checked_shl(u32::try_from(index).ok()?))
            .is_some_and(|bit| self.seen & bit != 0)
    }

    fn key(&mut self, key: &'a str, value: &'a str) -> Result<(), Refusal<'a>> {
        let keys = match self.open {
            Open::None => return Err(Refusal::KeyOutsideStanza(key)),
            Open::Service => SERVICE_KEYS,
            Open::Account(_) => ACCOUNT_KEYS,
            Open::Directory(_) => DIRECTORY_KEYS,
            Open::Unit(_) => UNIT_KEYS,
        };
        self.mark(keys, key)?;
        if value.is_empty() {
            return Err(Refusal::EmptyValue(key));
        }
        match self.open {
            Open::None => Err(Refusal::KeyOutsideStanza(key)),
            Open::Service => self.service_key(key, value),
            Open::Account(index) => self.account_key(index, value),
            Open::Directory(index) => self.directory_key(index, key, value),
            Open::Unit(index) => self.unit_key(index, key, value),
        }
    }

    fn command(&mut self, value: &'a str) -> Result<Command<'a>, Refusal<'a>> {
        let command = command(value)?;
        if self.service.first_program.is_empty() {
            self.service.first_program = command.program();
        }
        Ok(command)
    }

    fn service_key(&mut self, key: &'a str, value: &'a str) -> Result<(), Refusal<'a>> {
        match key {
            "name" => {
                if !plain_name(value) {
                    return Err(Refusal::ServiceName(value));
                }
                self.service.name = value;
            }
            "interface" => {
                let interface = canonical(value)
                    .and_then(|digits| digits.parse::<u32>().ok())
                    .filter(|interface| *interface >= 1)
                    .ok_or(Refusal::Interface(value))?;
                if interface > INTERFACE {
                    return Err(Refusal::InterfaceTooNew {
                        declared: interface,
                        supported: INTERFACE,
                    });
                }
                self.service.interface = interface;
            }
            "state-version" => {
                self.service.state_version = canonical(value)
                    .and_then(|digits| digits.parse::<u64>().ok())
                    .ok_or(Refusal::StateVersion(value))?;
            }
            "image-tools" => {
                let tools = words(value)?;
                for tool in tools.iter() {
                    if tool == LOGIN {
                        return Err(Refusal::ImpliedTool);
                    }
                    if !tool.strip_prefix("/bin/").is_some_and(program_name) {
                        return Err(Refusal::ImageTool(tool));
                    }
                }
                self.service.image_tools = tools;
            }
            "config" => {
                let config = words(value)?;
                if let Some(name) = config.iter().find(|name| !plain_name(name)) {
                    return Err(Refusal::Name(name));
                }
                self.service.config = config;
            }
            "backup" => self.service.backup = Some(self.command(value)?),
            "restore" => self.service.restore = Some(self.command(value)?),
            _ => self.service.install_timeout = seconds(value)?,
        }
        Ok(())
    }

    fn account_key(&mut self, index: usize, value: &'a str) -> Result<(), Refusal<'a>> {
        if !self.service.config.contains(value) {
            return Err(Refusal::UndeclaredConfig(value));
        }
        if let Some(account) = self.storage.accounts.get_mut(index) {
            account.ssh = Some(value);
        }
        Ok(())
    }

    fn declared_account(&self, name: &'a str) -> Result<&'a str, Refusal<'a>> {
        let accounts = self.storage.accounts.get(..self.accounts).unwrap_or(&[]);
        if accounts.iter().any(|account| account.name == name) {
            Ok(name)
        } else {
            Err(Refusal::UndeclaredAccount(name))
        }
    }

    fn directory_key(
        &mut self,
        index: usize,
        key: &'a str,
        value: &'a str,
    ) -> Result<(), Refusal<'a>> {
        let mode = if key == "mode" { mode(value)? } else { 0 };
        let account = if key == "mode" {
            ""
        } else {
            self.declared_account(value)?
        };
        if let Some(directory) = self.storage.directories.get_mut(index) {
            match key {
                "owner" => directory.owner = account,
                "group" => directory.group = Some(account),
                _ => directory.mode = mode,
            }
        }
        Ok(())
    }

    fn unit_key(&mut self, index: usize, key: &'a str, value: &'a str) -> Result<(), Refusal<'a>> {
        let mut unit = self
            .storage
            .units
            .get(index)
            .copied()
            .ok_or(Refusal::TooMany("unit"))?;
        match key {
            "type" => {
                unit.kind = match value {
                    "oneshot" => UnitType::Oneshot,
                    "daemon" => UnitType::Daemon,
                    other => return Err(Refusal::Type(other)),
                }
            }
            "account" => unit.account = self.declared_account(value)?,
            "exec" => unit.exec = self.command(value)?,
            "ready" => unit.ready = Some(self.command(value)?),
            "ready-timeout" => unit.ready_timeout = Some(seconds(value)?),
            "timeout" => unit.timeout = Some(seconds(value)?),
            "stop-timeout" => unit.stop_timeout = Some(seconds(value)?),
            "restart" => {
                unit.restart = Some(match value {
                    "always" => Restart::Always,
                    "on-failure" => Restart::OnFailure,
                    "never" => Restart::Never,
                    other => return Err(Refusal::Restart(other)),
                })
            }
            "after" => unit.after = names(value)?,
            "requires" => unit.requires = names(value)?,
            "memory-max" => unit.memory_max = Some(byte_count(value)?),
            "pids-max" => {
                unit.pids_max = Some(
                    canonical(value)
                        .and_then(|digits| digits.parse::<u64>().ok())
                        .filter(|count| *count != 0)
                        .ok_or(Refusal::Count(value))?,
                )
            }
            "cpu-weight" => {
                unit.cpu_weight = Some(
                    canonical(value)
                        .and_then(|digits| digits.parse::<u32>().ok())
                        .filter(|weight| (1..=10_000).contains(weight))
                        .ok_or(Refusal::Weight(value))?,
                )
            }
            "condition" => {
                let config = value
                    .strip_prefix("config/")
                    .filter(|name| self.service.config.contains(name))
                    .ok_or(Refusal::Condition(value))?;
                unit.condition = Some(config);
            }
            _ => unit.listen = listeners(value)?,
        }
        if let Some(slot) = self.storage.units.get_mut(index) {
            *slot = unit;
        }
        Ok(())
    }

    /// Checks that need the whole stanza, as it closes.
    fn close(&mut self) -> Result<(), Error<'a>> {
        let open = core::mem::replace(&mut self.open, Open::None);
        let refuse = |refusal| Err(Error::at(self.header, refusal));
        match open {
            Open::None | Open::Account(_) => {}
            Open::Service => {
                for key in ["name", "interface", "state-version"] {
                    if !self.saw(SERVICE_KEYS, key) {
                        return refuse(Refusal::MissingKey(key));
                    }
                }
                if self.service.backup.is_some() != self.service.restore.is_some() {
                    return refuse(Refusal::BackupWithoutRestore);
                }
            }
            Open::Directory(_) => {
                for key in ["owner", "mode"] {
                    if !self.saw(DIRECTORY_KEYS, key) {
                        return refuse(Refusal::MissingKey(key));
                    }
                }
            }
            Open::Unit(index) => {
                for key in ["type", "account", "exec"] {
                    if !self.saw(UNIT_KEYS, key) {
                        return refuse(Refusal::MissingKey(key));
                    }
                }
                let Some(unit) = self.storage.units.get(index) else {
                    return refuse(Refusal::TooMany("unit"));
                };
                let refused = match unit.kind {
                    UnitType::Oneshot => ["ready", "ready-timeout", "restart", "listen"]
                        .into_iter()
                        .find(|key| self.saw(UNIT_KEYS, key)),
                    UnitType::Daemon => Some("timeout").filter(|key| self.saw(UNIT_KEYS, key)),
                };
                if let Some(key) = refused {
                    return refuse(Refusal::NotForType(key));
                }
                if unit.ready_timeout.is_some() && unit.ready.is_none() {
                    return refuse(Refusal::ReadyTimeoutWithoutReady);
                }
            }
        }
        Ok(())
    }

    /// Close the last stanza and check what spans the units.
    fn finish(mut self) -> Result<Manifest<'s, 'a>, Error<'a>> {
        self.close()?;
        if self.phase == Phase::Start {
            return Err(Error::at(0, Refusal::NoService));
        }
        let Parser {
            storage,
            service,
            accounts,
            directories,
            units,
            ..
        } = self;
        let storage: &'s Storage<'a> = storage;
        let units = storage.units.get(..units).unwrap_or(&[]);
        if units.is_empty() {
            return Err(Error::at(0, Refusal::NoUnits));
        }
        let own = |name: &str| units.iter().position(|unit| unit.name == name);
        for (index, unit) in units.iter().enumerate() {
            for name in unit.dependencies() {
                if BASE_DEPENDENCIES.contains(&name) {
                    continue;
                }
                if name == unit.name {
                    return Err(Error::at(0, Refusal::SelfDependency(name)));
                }
                if own(name).is_none() {
                    let prefixed = name
                        .strip_prefix(service.name)
                        .is_some_and(|rest| rest.starts_with('-'));
                    return Err(Error::at(
                        0,
                        if prefixed {
                            Refusal::UndeclaredUnit(name)
                        } else {
                            Refusal::Dependency(name)
                        },
                    ));
                }
            }
            if reaches(units, index) {
                return Err(Error::at(0, Refusal::DependencyCycle(unit.name)));
            }
            let earlier = units.get(..index).unwrap_or(&[]);
            if let Some(port) = unit.ports().find(|port| {
                earlier
                    .iter()
                    .any(|other| other.ports().any(|p| p == *port))
            }) {
                return Err(Error::at(0, Refusal::DuplicatePort(port)));
            }
        }
        Ok(Manifest {
            service,
            accounts: storage.accounts.get(..accounts).unwrap_or(&[]),
            directories: storage.directories.get(..directories).unwrap_or(&[]),
            units,
        })
    }
}

/// Whether unit `start` reaches itself through the bundle's own units.
fn reaches(units: &[Unit<'_>], start: usize) -> bool {
    let mut seen = [false; MAX_UNITS];
    let mut stack = [0usize; MAX_UNITS];
    let mut depth = 0usize;
    let mut current = start;
    loop {
        let Some(unit) = units.get(current) else {
            return false;
        };
        for name in unit.dependencies() {
            let Some(next) = units.iter().position(|unit| unit.name == name) else {
                continue;
            };
            if next == start {
                return true;
            }
            if let Some(flag) = seen.get_mut(next).filter(|flag| !**flag) {
                *flag = true;
                if let Some(slot) = stack.get_mut(depth) {
                    *slot = next;
                    depth += 1;
                }
            }
        }
        let Some(next) = depth.checked_sub(1) else {
            return false;
        };
        depth = next;
        let Some(next) = stack.get(depth) else {
            return false;
        };
        current = *next;
    }
}

/// Lowercase letters, digits and `-`, 1 to `MAX_NAME` bytes, starting
/// with a letter: services, accounts, directories and config files.
fn plain_name(name: &str) -> bool {
    name.len() <= MAX_NAME
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn account_name(name: &str) -> Result<(), Refusal<'_>> {
    if !plain_name(name) {
        return Err(Refusal::Name(name));
    }
    let ledger = ["tda", "tdw"].into_iter().any(|prefix| {
        name.strip_prefix(prefix)
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
    });
    if name == "root" || ledger {
        return Err(Refusal::ReservedAccount(name));
    }
    Ok(())
}

/// Lowercase letters, digits and `-`, 1 to `MAX_UNIT_NAME` bytes: a unit
/// name, whether declared or named as a dependency.
fn unit_syntax(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_UNIT_NAME
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn unit_name<'a>(service: &str, name: &'a str) -> Result<(), Refusal<'a>> {
    if !unit_syntax(name) {
        return Err(Refusal::UnitName(name));
    }
    let suffixed = name
        .strip_prefix(service)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|rest| !rest.is_empty());
    if service.is_empty() || !suffixed {
        return Err(Refusal::UnitPrefix(name));
    }
    // A service named `td` could otherwise declare `td-firstboot`, and one
    // named `services` the base unit every rendered unit follows.
    if BASE_DEPENDENCIES.contains(&name) || name == SERVICES_PREPARE {
        return Err(Refusal::HeldUnit(name));
    }
    Ok(())
}

/// A program's file name below `bin/`.
fn program_name(name: &str) -> bool {
    name.len() <= MAX_NAME
        && name
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_.".contains(&byte)
        })
}

/// `digits` when it is a canonical decimal: digits only, no leading zero
/// but zero's own.
fn canonical(digits: &str) -> Option<&str> {
    (!digits.is_empty()
        && digits.bytes().all(|byte| byte.is_ascii_digit())
        && (digits == "0" || !digits.starts_with('0')))
    .then_some(digits)
}

fn seconds(value: &str) -> Result<u32, Refusal<'_>> {
    canonical(value)
        .and_then(|digits| digits.parse::<u32>().ok())
        .filter(|seconds| (1..=MAX_SECONDS).contains(seconds))
        .ok_or(Refusal::Seconds(value))
}

fn byte_count(value: &str) -> Result<u64, Refusal<'_>> {
    let (digits, scale) = [("K", 1u64 << 10), ("M", 1 << 20), ("G", 1 << 30)]
        .into_iter()
        .find_map(|(suffix, scale)| Some((value.strip_suffix(suffix)?, scale)))
        .unwrap_or((value, 1));
    canonical(digits)
        .and_then(|digits| digits.parse::<u64>().ok())
        .filter(|number| *number != 0)
        .and_then(|number| number.checked_mul(scale))
        .ok_or(Refusal::Bytes(value))
}

fn mode(value: &str) -> Result<u16, Refusal<'_>> {
    if value.len() != 4 || !value.bytes().all(|byte| (b'0'..=b'7').contains(&byte)) {
        return Err(Refusal::Mode(value));
    }
    let mode = u16::from_str_radix(value, 8).map_err(|_| Refusal::Mode(value))?;
    if mode & REFUSED_MODE_BITS != 0 {
        return Err(Refusal::ModeBits(mode));
    }
    Ok(mode)
}

/// A space-separated list of distinct words.
fn words(value: &str) -> Result<Words<'_>, Refusal<'_>> {
    let list = Words(value);
    for (index, word) in list.iter().enumerate() {
        if index >= MAX_WORDS {
            return Err(Refusal::TooManyWords);
        }
        if list.iter().take(index).any(|earlier| earlier == word) {
            return Err(Refusal::DuplicateWord(word));
        }
    }
    Ok(list)
}

/// A comma-separated list of distinct unit names; what each names is
/// checked once every unit is known.
fn names(value: &str) -> Result<Names<'_>, Refusal<'_>> {
    let list = Names(value);
    for (index, name) in value
        .split(',')
        .map(|name| name.trim_matches(' '))
        .enumerate()
    {
        if index >= MAX_WORDS {
            return Err(Refusal::TooManyWords);
        }
        if !unit_syntax(name) {
            return Err(Refusal::UnitName(name));
        }
        if list.iter().take(index).any(|earlier| earlier == name) {
            return Err(Refusal::DuplicateWord(name));
        }
    }
    Ok(list)
}

fn command(value: &str) -> Result<Command<'_>, Refusal<'_>> {
    let command = Command(value);
    let program = command.program();
    if !program.strip_prefix("bin/").is_some_and(program_name) {
        return Err(Refusal::Program(program));
    }
    for (index, word) in command.0.split_ascii_whitespace().enumerate() {
        if index >= MAX_WORDS {
            return Err(Refusal::TooManyWords);
        }
        if word
            .bytes()
            .any(|byte| matches!(byte, b'\'' | b'"' | b'\\'))
        {
            return Err(Refusal::Argument(word));
        }
    }
    Ok(command)
}

fn listeners(value: &str) -> Result<[Option<SocketAddr>; MAX_LISTEN], Refusal<'_>> {
    let mut listen = [None; MAX_LISTEN];
    for (index, word) in value.split_ascii_whitespace().enumerate() {
        let address = listen_address(word).ok_or(Refusal::Listen(word))?;
        let port = address.port();
        if BASE_PORTS.contains(&port) {
            return Err(Refusal::BasePort(port));
        }
        if listen
            .iter()
            .flatten()
            .any(|held: &SocketAddr| held.port() == port)
        {
            return Err(Refusal::DuplicatePort(port));
        }
        let slot = listen.get_mut(index).ok_or(Refusal::TooManyListeners)?;
        *slot = Some(address);
    }
    Ok(listen)
}

/// Whether `word` is how `address` displays, so the manifest spells each
/// listener one way.
fn canonical_address(address: &SocketAddr, word: &str) -> bool {
    let mut text = Text {
        bytes: [0; 64],
        len: 0,
    };
    fmt::write(&mut text, format_args!("{address}")).is_ok()
        && text.bytes.get(..text.len) == Some(word.as_bytes())
}

/// A fixed buffer to format into without allocating.
struct Text {
    bytes: [u8; 64],
    len: usize,
}

impl fmt::Write for Text {
    fn write_str(&mut self, part: &str) -> fmt::Result {
        let end = self.len.checked_add(part.len()).ok_or(fmt::Error)?;
        self.bytes
            .get_mut(self.len..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(part.as_bytes());
        self.len = end;
        Ok(())
    }
}

// The bundle tree (SERVICES.md, "Bundle layout and identity"), relative to
// its root.
pub const MANIFEST: &str = "manifest";
pub const PROVENANCE: &str = "provenance";
pub const PROGRAMS: &str = "bin";
pub const SHARE: &str = "share";
/// Debug companions, as in recipe outputs: `lib/debug/bin/NAME.debug`.
pub const COMPANIONS: &str = "lib/debug/bin";
pub const COMPANION_SUFFIX: &str = ".debug";
/// The profiler's coverage marker beside the companions.
pub const ASSEMBLY_MARKER: &str = ".td-assembly-exception";
/// A bundle's recipe is its service name and this.
pub const RECIPE_SUFFIX: &str = "-bundle";
/// The directory of a bundle recipe's output that holds the tree: a top-level
/// `manifest` in a store output is reserved to application packages.
pub const RECIPE_TREE: &str = "bundle";

/// Whether `name` is a service name: lowercase letters, digits and `-`,
/// 1 to `MAX_NAME` bytes, starting with a letter.
pub fn is_service_name(name: &str) -> bool {
    plain_name(name)
}

/// Whether `name` may be a program's file name below `bin/`.
pub fn is_program_name(name: &str) -> bool {
    program_name(name)
}

/// Why an ELF is not a static PIE (SERVICES.md, "Runtime libraries").
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ElfRefusal {
    /// Not a 64-bit little-endian ELF, or headers outside the file.
    Malformed,
    /// A program interpreter: a dynamically linked program.
    Interpreter,
    Needed,
    RunPath,
    /// `ET_EXEC`: static, but loaded at a fixed address.
    FixedAddress,
    /// Neither an executable nor a shared object.
    Kind(u16),
    /// `ET_DYN` without `DF_1_PIE`.
    SharedObject,
}

impl fmt::Display for ElfRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Malformed => f.write_str("is not a well-formed x86-64 ELF"),
            Self::Interpreter => f.write_str(
                "names a program interpreter (PT_INTERP), so it is dynamically linked, \
                 not a static PIE",
            ),
            Self::Needed => f.write_str("needs shared libraries (DT_NEEDED), not a static PIE"),
            Self::RunPath => {
                f.write_str("carries a run path (DT_RPATH or DT_RUNPATH), not a static PIE")
            }
            Self::FixedAddress => {
                f.write_str("is static but not position-independent (ET_EXEC), not a static PIE")
            }
            Self::Kind(kind) => write!(f, "is ELF type {kind}, not an executable"),
            Self::SharedObject => {
                f.write_str("is a shared object (ET_DYN without DF_1_PIE), not a static PIE")
            }
        }
    }
}

pub fn is_elf(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x7fELF")
}

fn le<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    bytes.get(at..at.checked_add(N)?)?.try_into().ok()
}

fn le_u16(bytes: &[u8], at: usize) -> Option<u16> {
    le(bytes, at).map(u16::from_le_bytes)
}

fn le_u32(bytes: &[u8], at: usize) -> Option<u32> {
    le(bytes, at).map(u32::from_le_bytes)
}

fn le_u64(bytes: &[u8], at: usize) -> Option<u64> {
    le(bytes, at).map(u64::from_le_bytes)
}

fn file_range(bytes: &[u8], offset: u64, size: u64) -> Option<&[u8]> {
    let start = usize::try_from(offset).ok()?;
    let end = start.checked_add(usize::try_from(size).ok()?)?;
    bytes.get(start..end)
}

/// Accept `elf` only as a static position-independent executable, as the
/// loader sees it: no `PT_INTERP`, no `DT_NEEDED`, `DT_RPATH` or
/// `DT_RUNPATH`, `ET_DYN`, and `DF_1_PIE`, which tells a PIE from a
/// shared object.
pub fn static_pie(elf: &[u8]) -> Result<(), ElfRefusal> {
    const ET_EXEC: u16 = 2;
    const ET_DYN: u16 = 3;
    const PT_DYNAMIC: u32 = 2;
    const PT_INTERP: u32 = 3;
    const PHDR: usize = 56;
    const DT_NULL: u64 = 0;
    const DT_NEEDED: u64 = 1;
    const DT_RPATH: u64 = 15;
    const DT_RUNPATH: u64 = 29;
    const DT_FLAGS_1: u64 = 0x6fff_fffb;
    const DF_1_PIE: u64 = 0x0800_0000;
    const EHDR: usize = 64;
    const EM_X86_64: u16 = 62;
    const EV_CURRENT: u8 = 1;
    if !is_elf(elf)
        || elf.len() < EHDR
        || elf.get(4) != Some(&2)
        || elf.get(5) != Some(&1)
        || elf.get(6) != Some(&EV_CURRENT)
        || le_u16(elf, 0x12) != Some(EM_X86_64)
        || le_u32(elf, 0x14) != Some(u32::from(EV_CURRENT))
    {
        return Err(ElfRefusal::Malformed);
    }
    let kind = le_u16(elf, 0x10).ok_or(ElfRefusal::Malformed)?;
    let table = le_u64(elf, 0x20).ok_or(ElfRefusal::Malformed)?;
    let entry_size = usize::from(le_u16(elf, 0x36).ok_or(ElfRefusal::Malformed)?);
    let entries = usize::from(le_u16(elf, 0x38).ok_or(ElfRefusal::Malformed)?);
    if entries != 0 && entry_size < PHDR {
        return Err(ElfRefusal::Malformed);
    }
    let table = usize::try_from(table).map_err(|_| ElfRefusal::Malformed)?;
    let mut dynamic = None;
    for index in 0..entries {
        let at = index
            .checked_mul(entry_size)
            .and_then(|offset| offset.checked_add(table))
            .ok_or(ElfRefusal::Malformed)?;
        let header = elf
            .get(at..at.checked_add(PHDR).ok_or(ElfRefusal::Malformed)?)
            .ok_or(ElfRefusal::Malformed)?;
        let segment = le_u32(header, 0).ok_or(ElfRefusal::Malformed)?;
        if segment == PT_INTERP {
            return Err(ElfRefusal::Interpreter);
        }
        if segment == PT_DYNAMIC {
            if dynamic.is_some() {
                return Err(ElfRefusal::Malformed);
            }
            let offset = le_u64(header, 8).ok_or(ElfRefusal::Malformed)?;
            let size = le_u64(header, 32).ok_or(ElfRefusal::Malformed)?;
            dynamic = Some(file_range(elf, offset, size).ok_or(ElfRefusal::Malformed)?);
        }
    }
    // A dynamic section is whole entries ending in DT_NULL.
    let mut flags = 0;
    let mut terminated = dynamic.is_none();
    let (entries, rest) = dynamic.unwrap_or_default().as_chunks::<16>();
    if !rest.is_empty() {
        return Err(ElfRefusal::Malformed);
    }
    for entry in entries {
        let tag = le_u64(entry, 0).ok_or(ElfRefusal::Malformed)?;
        match tag {
            DT_NULL => {
                terminated = true;
                break;
            }
            DT_NEEDED => return Err(ElfRefusal::Needed),
            DT_RPATH | DT_RUNPATH => return Err(ElfRefusal::RunPath),
            DT_FLAGS_1 => flags = le_u64(entry, 8).ok_or(ElfRefusal::Malformed)?,
            _ => {}
        }
    }
    if !terminated {
        return Err(ElfRefusal::Malformed);
    }
    match kind {
        ET_EXEC => Err(ElfRefusal::FixedAddress),
        ET_DYN if flags & DF_1_PIE == 0 => Err(ElfRefusal::SharedObject),
        ET_DYN => Ok(()),
        other => Err(ElfRefusal::Kind(other)),
    }
}

/// The version a td-db schema declares in its opening statement,
/// `store NAME version N;`, after any blanks and `--` comments.
pub fn schema_version(schema: &[u8]) -> Option<u64> {
    let mut rest = schema;
    let mut token = || -> Option<&[u8]> {
        loop {
            match rest {
                [b' ' | b'\t' | b'\n', tail @ ..] => rest = tail,
                [b'-', b'-', ..] => {
                    let end = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
                    rest = rest.get(end..)?;
                }
                _ => break,
            }
        }
        let first = *rest.first()?;
        let word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
        let length = if first == b';' {
            1
        } else if word(&first) {
            rest.iter().position(|b| !word(b)).unwrap_or(rest.len())
        } else {
            return None;
        };
        let (head, tail) = rest.split_at_checked(length)?;
        rest = tail;
        Some(head)
    };
    let name = |t: &[u8]| {
        t.first()
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
    };
    if token()? != b"store" || !name(token()?) || token()? != b"version" {
        return None;
    }
    let digits = core::str::from_utf8(token()?).ok()?;
    let version = canonical(digits)?.parse::<u64>().ok().filter(|v| *v >= 1)?;
    (token()? == b";").then_some(version)
}

/// The provenance format `Provenance` writes and reads.
pub const PROVENANCE_FORMAT: u32 = 1;

/// What `td-builder bundle` records inside the hashed tree (SERVICES.md,
/// "Bundle layout and identity"): the source commit and whether the
/// checkout was clean, the bundle recipe and its output's NAR hash, and
/// the closure query's provenance claims for that output.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Provenance<'a> {
    pub service: &'a str,
    pub recipe: &'a str,
    pub version: &'a str,
    /// The recipe output's NAR SHA-256, 64 lowercase hex digits.
    pub output: &'a str,
    /// A full git object name, lowercase hex.
    pub commit: &'a str,
    pub clean: bool,
    /// `claim=` lines, each ending in a line feed; `ClaimLines` writes them.
    pub claims: &'a str,
}

/// Why a provenance file was refused: what its line should have held.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProvenanceError {
    pub line: u32,
    pub expected: &'static str,
}

impl fmt::Display for ProvenanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "provenance line {}: expected {}",
            self.line, self.expected
        )
    }
}

impl fmt::Display for Provenance<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "format={PROVENANCE_FORMAT}\nservice={}\nrecipe={}\nversion={}\n\
             output-nar-sha256={}\ncommit={}\ntree={}\n{}",
            self.service,
            self.recipe,
            self.version,
            self.output,
            self.commit,
            if self.clean { "clean" } else { "dirty" },
            self.claims
        )
    }
}

/// The closure query's report as `claim=` lines: one per nonblank report
/// line, its tab separators written as spaces.
#[derive(Clone, Copy, Debug)]
pub struct ClaimLines<'a>(pub &'a str);

impl fmt::Display for ClaimLines<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for line in self.0.split('\n').filter(|line| !line.is_empty()) {
            f.write_str("claim=")?;
            for (index, field) in line.split('\t').enumerate() {
                if index != 0 {
                    f.write_str(" ")?;
                }
                f.write_str(field)?;
            }
            f.write_str("\n")?;
        }
        Ok(())
    }
}

impl<'a> Provenance<'a> {
    /// Each claim, without its `claim=`.
    pub fn claims(&self) -> impl Iterator<Item = &'a str> {
        self.claims
            .split('\n')
            .filter_map(|line| line.strip_prefix("claim="))
    }
}

fn lower_hex(text: &str, lengths: &[usize]) -> bool {
    lengths.contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Parse and validate a provenance file.
pub fn parse_provenance(text: &[u8]) -> Result<Provenance<'_>, ProvenanceError> {
    let refuse = |line: usize, expected| ProvenanceError {
        line: u32::try_from(line).unwrap_or(u32::MAX),
        expected,
    };
    if text.len() > MAX_BYTES {
        return Err(refuse(0, "at most 64 KiB"));
    }
    if text
        .iter()
        .any(|&b| b != b'\n' && !(b' '..=b'~').contains(&b))
    {
        return Err(refuse(0, "printable ASCII and line feeds"));
    }
    let text = core::str::from_utf8(text).map_err(|_| refuse(0, "ASCII"))?;
    let body = text
        .strip_suffix('\n')
        .ok_or(refuse(0, "a final line feed"))?;
    let mut lines = body.split('\n');
    let mut field = |line: usize, key: &str, expected| {
        lines
            .next()
            .and_then(|text| text.strip_prefix(key))
            .and_then(|text| text.strip_prefix('='))
            .ok_or(refuse(line, expected))
    };
    if field(1, "format", "format=1")? != "1" {
        return Err(refuse(1, "format=1"));
    }
    let service = field(2, "service", "service=NAME")?;
    let recipe = field(3, "recipe", "recipe=SERVICE-bundle")?;
    let version = field(4, "version", "version=VERSION")?;
    let output = field(5, "output-nar-sha256", "output-nar-sha256=HEX")?;
    let commit = field(6, "commit", "commit=HEX")?;
    let tree = field(7, "tree", "tree=clean or tree=dirty")?;
    if !is_service_name(service) {
        return Err(refuse(2, "a service name"));
    }
    let named = recipe
        .strip_prefix(service)
        .and_then(|rest| rest.strip_prefix(RECIPE_SUFFIX))
        .is_some_and(str::is_empty);
    if !named {
        return Err(refuse(3, "the service name and -bundle"));
    }
    if version.is_empty() || version.contains(' ') {
        return Err(refuse(4, "a version without spaces"));
    }
    if !lower_hex(output, &[64]) {
        return Err(refuse(5, "64 lowercase hex digits"));
    }
    if !lower_hex(commit, &[40, 64]) {
        return Err(refuse(6, "a full commit name in lowercase hex"));
    }
    let clean = match tree {
        "clean" => true,
        "dirty" => false,
        _ => return Err(refuse(7, "tree=clean or tree=dirty")),
    };
    let claims_at = body
        .split('\n')
        .take(7)
        .map(|line| line.len() + 1)
        .sum::<usize>();
    let claims = text.get(claims_at..).unwrap_or("");
    for (index, line) in claims.split_terminator('\n').enumerate() {
        if line.strip_prefix("claim=").is_none_or(str::is_empty) {
            return Err(refuse(index.saturating_add(8), "claim=CLAIM"));
        }
    }
    Ok(Provenance {
        service,
        recipe,
        version,
        output,
        commit,
        clean,
        claims,
    })
}

// The bundle table (SERVICES.md, "Boot"): td-svc reads it beside its own
// table and holds each section to the bundle rules. One `[bundle NAME]`
// stanza per installed service, then that service's units as td-svc
// stanzas.

/// Where installed services live: `/var/opt/<service>/`.
pub const SERVICE_ROOT: &str = "/var/opt";
/// The rendered bundle table td-svc reads after `/etc/td-svc.conf`.
pub const TABLE_PATH: &str = "/var/lib/td-svc/bundles.conf";
/// The header word of a service's section: `[bundle NAME]`.
pub const TABLE_HEADER: &str = "bundle";
/// The base oneshot that creates the runtime directories; every rendered
/// unit orders itself after it.
pub const SERVICES_PREPARE: &str = "services-prepare";
/// Where every bundle unit logs: `/var/log/svc/<unit>.log`.
pub const LOG_DIR: &str = "/var/log/svc";
/// td-login's verbs: a service-only account, and an SSH entry account,
/// which `exec-service-as` refuses.
pub const EXEC_SERVICE_AS: &str = "exec-service-as";
pub const EXEC_AS: &str = "exec-as";
/// What boot publishes in passwd for a service account (SERVICES.md,
/// "Accounts"): the marker of a service-only account and its shell, and
/// the marker of an SSH entry account, whose shell is its bundle program.
pub const SERVICE_ONLY_MARKER: &str = "!td-service";
pub const NO_SHELL: &str = "/bin/false";
pub const KEY_ONLY_MARKER: &str = "td-service-key-only";

/// Whether `text` is a bundle ID: 64 lowercase hex digits.
pub fn is_digest(text: &str) -> bool {
    lower_hex(text, &[64])
}

/// A listener as the manifest and td-svc spell it: a TCP address as Rust
/// displays it, on a port other than 0.
pub fn listen_address(word: &str) -> Option<SocketAddr> {
    word.parse::<SocketAddr>()
        .ok()
        .filter(|address| address.port() != 0 && canonical_address(address, word))
}

/// A directory mode as a manifest spells it: four octal digits, without
/// setuid, sticky, or group or other write.
pub fn directory_mode(value: &str) -> Option<u16> {
    mode(value).ok()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RenderError {
    /// The bundle ID is not 64 lowercase hex digits.
    Digest,
    /// The caller's buffer refused the text.
    Write,
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Digest => "a bundle ID is 64 lowercase hex digits",
            Self::Write => "the rendered table did not fit",
        })
    }
}

impl Manifest<'_, '_> {
    /// Write this service's section of the bundle table for the bundle
    /// `digest`, into the caller's buffer. Every program is reached by
    /// its versioned path, through td-login as the unit's account; every
    /// unit orders itself after `services-prepare`, stops its leaf and
    /// logs to `/var/log/svc/<unit>.log`.
    pub fn render(&self, digest: &str, out: &mut impl fmt::Write) -> Result<(), RenderError> {
        if !is_digest(digest) {
            return Err(RenderError::Digest);
        }
        self.write_section(digest, out)
            .map_err(|_| RenderError::Write)
    }

    fn write_section(&self, digest: &str, out: &mut impl fmt::Write) -> fmt::Result {
        let service = self.service.name;
        writeln!(out, "[{TABLE_HEADER} {service}]")?;
        writeln!(out, "interface={}", self.service.interface)?;
        writeln!(out, "digest={digest}")?;
        for directory in self.directories {
            if directory.kind == DirectoryKind::Runtime {
                writeln!(
                    out,
                    "runtime-dir={} {} {} {:04o}",
                    directory.name,
                    directory.owner,
                    directory.group.unwrap_or("-"),
                    directory.mode
                )?;
            }
        }
        for unit in self.units {
            let launch = Launch {
                verb: if self
                    .accounts
                    .iter()
                    .any(|account| account.name == unit.account && account.ssh.is_some())
                {
                    EXEC_AS
                } else {
                    EXEC_SERVICE_AS
                },
                account: unit.account,
                service,
                digest,
            };
            writeln!(out, "\n[{}]", unit.name)?;
            writeln!(
                out,
                "type={}",
                match unit.kind {
                    UnitType::Oneshot => "oneshot",
                    UnitType::Daemon => "daemon",
                }
            )?;
            writeln!(out, "exec={}", launch.of(unit.exec))?;
            if let Some(ready) = unit.ready {
                writeln!(out, "ready={}", launch.of(ready))?;
            }
            for (key, value) in [
                ("ready-timeout", unit.ready_timeout),
                ("timeout", unit.timeout),
                ("stop-timeout", unit.stop_timeout),
                ("cpu-weight", unit.cpu_weight),
            ] {
                if let Some(value) = value {
                    writeln!(out, "{key}={value}")?;
                }
            }
            for (key, value) in [("memory-max", unit.memory_max), ("pids-max", unit.pids_max)] {
                if let Some(value) = value {
                    writeln!(out, "{key}={value}")?;
                }
            }
            if let Some(restart) = unit.restart {
                writeln!(
                    out,
                    "restart={}",
                    match restart {
                        Restart::Always => "always",
                        Restart::OnFailure => "on-failure",
                        Restart::Never => "never",
                    }
                )?;
            }
            // Required as well as ordered: a unit never starts beside a
            // runtime directory services-prepare refused to make.
            write!(out, "after={SERVICES_PREPARE}")?;
            for name in unit.after.iter() {
                write!(out, ",{name}")?;
            }
            writeln!(out)?;
            write!(out, "requires={SERVICES_PREPARE}")?;
            for name in unit.requires.iter() {
                write!(out, ",{name}")?;
            }
            writeln!(out)?;
            if let Some(config) = unit.condition {
                writeln!(
                    out,
                    "condition-path={SERVICE_ROOT}/{service}/config/{config}"
                )?;
            }
            let mut listen = unit.listen.iter().flatten();
            if let Some(first) = listen.next() {
                write!(out, "listen={first}")?;
                for address in listen {
                    write!(out, " {address}")?;
                }
                writeln!(out)?;
            }
            writeln!(out, "stop=leaf")?;
            writeln!(out, "log={LOG_DIR}/{}.log", unit.name)?;
        }
        Ok(())
    }
}

/// td-login's credential switch to a unit's account, in front of a bundle
/// program reached by its versioned path.
struct Launch<'a> {
    verb: &'static str,
    account: &'a str,
    service: &'a str,
    digest: &'a str,
}

impl<'a> Launch<'a> {
    fn of(&'a self, command: Command<'a>) -> Launched<'a> {
        Launched {
            launch: self,
            command,
        }
    }
}

struct Launched<'a> {
    launch: &'a Launch<'a>,
    command: Command<'a>,
}

impl fmt::Display for Launched<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Launch {
            verb,
            account,
            service,
            digest,
        } = self.launch;
        write!(
            f,
            "{LOGIN} {verb} {account} -- {SERVICE_ROOT}/{service}/bundles/{digest}/{}",
            self.command.program()
        )?;
        for argument in self.command.arguments() {
            write!(f, " {argument}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

    use super::*;

    /// The forge as a bundle: its three accounts, `/run` directories, ACME
    /// state and eight units.
    pub(crate) const FORGE: &str = "\
# The forge's bundle manifest.
[service]
name=forge
interface=1
state-version=12
image-tools=/bin/git /bin/ssh /bin/ssh-keygen
config=operator-keys primary backup known-hosts review
backup=bin/td-forge appliance backup
restore=bin/td-forge appliance restore
install-timeout=900

[account td-git]
ssh=operator-keys

[account td-publish]

[account td-review-https]

[runtime-dir td-forge]
owner=td-git
mode=0700

[runtime-dir td-publish]
owner=td-publish
group=td-git
mode=2750

[runtime-dir td-review-web]
owner=td-git
group=td-review-https
mode=2710

[state acme]
owner=td-git
mode=0711

[unit forge-db]
type=daemon
account=td-git
exec=bin/td-forge appliance database
ready=bin/td-forge appliance database-ready
ready-timeout=600
restart=always
after=netup,td-firstboot
requires=td-firstboot

[unit forge-prepare]
type=daemon
account=td-git
exec=bin/td-forge appliance prepare
after=netup,forge-db
requires=forge-db
restart=always

[unit forge-primary]
type=daemon
account=td-git
exec=bin/td-forge appliance watch-primary
after=netup,forge-db
requires=forge-db
restart=always

[unit forge-backup]
type=daemon
account=td-git
exec=bin/td-forge appliance watch-backup
after=netup,forge-db
requires=forge-db
restart=always

[unit forge-receive-primary]
type=daemon
account=td-publish
exec=bin/td-forge appliance serve-primary
after=netup
restart=always

[unit forge-receive-backup]
type=daemon
account=td-publish
exec=bin/td-forge appliance serve-backup
after=netup
restart=always

[unit forge-review-scgi]
type=daemon
account=td-git
condition=config/review
exec=bin/td-forge appliance review-scgi
after=netup, forge-db
requires=forge-db
restart=always

[unit forge-review-https]
type=daemon
account=td-review-https
condition=config/review
listen=0.0.0.0:80 0.0.0.0:443
exec=bin/td-forge appliance review-https
after=netup
restart=always
memory-max=256M
pids-max=64
cpu-weight=100
stop-timeout=20
";

    /// td-mta's shape once its td-db backend lands: its own database and
    /// one account and unit per profile.
    const MTA: &str = "\
[service]
name=mta
interface=1
state-version=46
config=domains acme-account
backup=bin/td-mta backup
restore=bin/td-mta restore

[account mta-db]
[account mta-frontend]
[account mta-receiver]
[account mta-relay]
[account mta-acme]

[runtime-dir td-mta-db]
owner=mta-db
group=mta-frontend
mode=2750

[state db]
owner=mta-db
mode=0700

[unit mta-db]
type=daemon
account=mta-db
exec=bin/td-db-server --config share/mail-db.conf
ready=bin/td-db-server ready
restart=always
after=netup

[unit mta-migrate]
type=oneshot
account=mta-db
exec=bin/td-mta migrate
timeout=1800
requires=mta-db

[unit mta-frontend]
type=daemon
account=mta-frontend
listen=[::]:443 [::]:80
exec=bin/td-mta frontend
requires=mta-db,mta-migrate
condition=config/domains
restart=always

[unit mta-receiver]
type=daemon
account=mta-receiver
listen=[::]:25
exec=bin/td-mta receiver
requires=mta-migrate
restart=always

[unit mta-relay]
type=daemon
account=mta-relay
exec=bin/td-mta relay
requires=mta-migrate
restart=on-failure

[unit mta-acme]
type=daemon
account=mta-acme
exec=bin/td-mta acme
requires=mta-migrate
condition=config/acme-account
restart=always
";

    const IMAGE_ACCOUNTS: &[&str] = &["root", "td-admin", "td-admin-build", "timmy"];

    fn machine() -> Machine<'static> {
        Machine {
            interface: INTERFACE,
            image_accounts: IMAGE_ACCOUNTS,
            held_accounts: &["mta-db"],
            held_units: &["sshd", "bootsuccess", "netup", "mta-db"],
            held_ports: &[25],
            held_runtime_dirs: &["td-svc", "td-authd"],
        }
    }

    fn refusal(text: &str) -> Error<'_> {
        let mut storage = Storage::new();
        match parse(text.as_bytes(), &mut storage) {
            Ok(_) => panic!("accepted:\n{text}"),
            Err(error) => error,
        }
    }

    /// `base` with its one occurrence of `old` replaced by `new`.
    fn edit(base: &str, old: &str, new: &str) -> String {
        assert_eq!(base.matches(old).count(), 1, "{old}");
        base.replacen(old, new, 1)
    }

    fn refused_with(text: &str, want: Refusal<'_>) {
        let error = refusal(text);
        assert_eq!(error.refusal, want, "{error}");
        assert!(!error.to_string().is_empty());
    }

    #[test]
    fn the_forge_manifest_is_accepted() {
        let mut storage = Storage::new();
        let manifest = parse(FORGE.as_bytes(), &mut storage).unwrap();
        manifest.admit(&machine()).unwrap();
        let service = manifest.service();
        assert_eq!(service.name, "forge");
        assert_eq!(service.interface, 1);
        assert_eq!(service.state_version, 12);
        assert_eq!(service.install_timeout, 900);
        assert_eq!(
            service.image_tools.iter().collect::<Vec<_>>(),
            ["/bin/git", "/bin/ssh", "/bin/ssh-keygen"]
        );
        assert!(service.config.contains("review"));
        let backup = service.backup.unwrap();
        assert_eq!(backup.program(), "bin/td-forge");
        assert_eq!(
            backup.arguments().collect::<Vec<_>>(),
            ["appliance", "backup"]
        );
        assert_eq!(manifest.ssh_shell(), "bin/td-forge");
        let accounts: Vec<_> = manifest
            .accounts()
            .iter()
            .map(|a| (a.name, a.ssh))
            .collect();
        assert_eq!(
            accounts,
            [
                ("td-git", Some("operator-keys")),
                ("td-publish", None),
                ("td-review-https", None)
            ]
        );
        assert_eq!(manifest.directories().len(), 4);
        let publish = manifest.directories()[1];
        assert_eq!(publish.kind, DirectoryKind::Runtime);
        assert_eq!(
            (publish.owner, publish.group, publish.mode),
            ("td-publish", Some("td-git"), 0o2750)
        );
        assert_eq!(manifest.directories()[3].kind, DirectoryKind::State);
        let units = manifest.units();
        assert_eq!(units.len(), 8);
        let database = units[0];
        assert_eq!(database.kind, UnitType::Daemon);
        assert_eq!(database.ready_timeout, Some(600));
        assert_eq!(database.restart, Some(Restart::Always));
        assert_eq!(
            database.dependencies().collect::<Vec<_>>(),
            ["netup", "td-firstboot", "td-firstboot"]
        );
        assert_eq!(
            units[6].after.iter().collect::<Vec<_>>(),
            ["netup", "forge-db"]
        );
        let https = units[7];
        assert_eq!(https.condition, Some("review"));
        assert_eq!(https.ports().collect::<Vec<_>>(), [80, 443]);
        assert_eq!(https.memory_max, Some(256 << 20));
        assert_eq!(
            (https.pids_max, https.cpu_weight, https.stop_timeout),
            (Some(64), Some(100), Some(20))
        );
    }

    #[test]
    fn an_mta_shaped_manifest_is_accepted() {
        let mut storage = Storage::new();
        let manifest = parse(MTA.as_bytes(), &mut storage).unwrap();
        let alone = Machine {
            held_accounts: &[],
            held_units: &["sshd"],
            held_ports: &[],
            ..machine()
        };
        manifest.admit(&alone).unwrap();
        assert_eq!(manifest.service().install_timeout, DEFAULT_INSTALL_TIMEOUT);
        assert_eq!(manifest.accounts().len(), 5);
        let migrate = manifest.units()[1];
        assert_eq!(
            (migrate.kind, migrate.timeout),
            (UnitType::Oneshot, Some(1800))
        );
        let ports: Vec<u16> = manifest
            .units()
            .iter()
            .flat_map(|unit| unit.ports())
            .collect();
        assert_eq!(ports, [443, 80, 25]);
        // A machine where another bundle holds its account refuses it.
        assert_eq!(
            manifest.admit(&machine()).unwrap_err().refusal,
            Refusal::HeldAccount("mta-db")
        );
    }

    #[test]
    fn root_and_image_accounts_are_refused() {
        refused_with(
            &edit(FORGE, "[account td-publish]", "[account root]"),
            Refusal::ReservedAccount("root"),
        );
        for ledger in ["tda65536", "tdw98304"] {
            refused_with(
                &edit(
                    FORGE,
                    "[account td-publish]",
                    &format!("[account {ledger}]"),
                ),
                Refusal::ReservedAccount(ledger),
            );
        }
        let text = FORGE.replace("td-publish", "td-admin");
        let mut storage = Storage::new();
        let manifest = parse(text.as_bytes(), &mut storage).unwrap();
        assert_eq!(
            manifest.admit(&machine()).unwrap_err().refusal,
            Refusal::ImageAccount("td-admin")
        );
        let other = Machine {
            held_accounts: &["td-git"],
            ..machine()
        };
        let mut storage = Storage::new();
        let manifest = parse(FORGE.as_bytes(), &mut storage).unwrap();
        assert_eq!(
            manifest.admit(&other).unwrap_err().refusal,
            Refusal::HeldAccount("td-git")
        );
        refused_with(
            &edit(
                FORGE,
                "account=td-publish\nexec=bin/td-forge appliance serve-primary",
                "account=nobody\nexec=bin/td-forge appliance serve-primary",
            ),
            Refusal::UndeclaredAccount("nobody"),
        );
        refused_with(
            &edit(
                FORGE,
                "[account td-publish]",
                "[account td-publish]\n[account td-publish]",
            ),
            Refusal::DuplicateName("td-publish"),
        );
    }

    #[test]
    fn console_and_session_keys_belong_to_the_image() {
        for key in IMAGE_KEYS {
            let text = edit(FORGE, "pids-max=64", &format!("pids-max=64\n{key}=x"));
            refused_with(&text, Refusal::ImageKey(key));
        }
        // Outside a unit they are simply unknown.
        refused_with(
            &edit(
                FORGE,
                "install-timeout=900",
                "install-timeout=900\ntty=ttyS0",
            ),
            Refusal::UnknownKey("tty"),
        );
    }

    #[test]
    fn a_unit_runs_only_bundle_programs() {
        for (value, program) in [
            ("/bin/td-forge appliance database", "/bin/td-forge"),
            (
                "/bin/td-login exec-as td-git -- bin/td-forge",
                "/bin/td-login",
            ),
            ("bin/../bin/td-forge", "bin/../bin/td-forge"),
            ("share/forge.tdb", "share/forge.tdb"),
            ("bin/sub/td-forge", "bin/sub/td-forge"),
            ("bin/", "bin/"),
            ("td-forge", "td-forge"),
        ] {
            refused_with(
                &edit(
                    FORGE,
                    "exec=bin/td-forge appliance database\n",
                    &format!("exec={value}\n"),
                ),
                Refusal::Program(program),
            );
        }
        refused_with(
            &edit(
                FORGE,
                "ready=bin/td-forge appliance database-ready",
                "ready=/bin/td-netd reach 127.0.0.1 22",
            ),
            Refusal::Program("/bin/td-netd"),
        );
        refused_with(
            &edit(
                FORGE,
                "backup=bin/td-forge appliance backup",
                "backup=/bin/sh -c x",
            ),
            Refusal::Program("/bin/sh"),
        );
        refused_with(
            &edit(
                FORGE,
                "exec=bin/td-forge appliance prepare",
                "exec=bin/td-forge 'appliance prepare'",
            ),
            Refusal::Argument("'appliance"),
        );
        refused_with(
            &edit(
                FORGE,
                "exec=bin/td-forge appliance prepare",
                "exec=bin/td-forge a\\ b",
            ),
            Refusal::Argument("a\\"),
        );
        let many = format!("exec=bin/td-forge{}", " x".repeat(MAX_WORDS));
        refused_with(
            &edit(FORGE, "exec=bin/td-forge appliance prepare", &many),
            Refusal::TooManyWords,
        );
    }

    #[test]
    fn ports_are_tcp_unique_and_never_the_base_images() {
        let listen = "listen=0.0.0.0:80 0.0.0.0:443";
        refused_with(
            &edit(FORGE, listen, "listen=0.0.0.0:22"),
            Refusal::BasePort(22),
        );
        refused_with(
            &edit(FORGE, listen, "listen=0.0.0.0:80 0.0.0.0:443 0.0.0.0:8080"),
            Refusal::TooManyListeners,
        );
        refused_with(
            &edit(FORGE, listen, "listen=0.0.0.0:80 [::]:80"),
            Refusal::DuplicatePort(80),
        );
        for bad in [
            "udp:0.0.0.0:53",
            "0.0.0.0:0",
            "0.0.0.0",
            "localhost:80",
            "0.0.0.0:080",
            "[0::0]:80",
        ] {
            refused_with(
                &edit(FORGE, listen, &format!("listen={bad}")),
                Refusal::Listen(bad),
            );
        }
        refused_with(
            &edit(
                FORGE,
                "exec=bin/td-forge appliance serve-backup",
                "exec=bin/td-forge appliance serve-backup\nlisten=[::]:443",
            ),
            Refusal::DuplicatePort(443),
        );
        let mut storage = Storage::new();
        let manifest = parse(FORGE.as_bytes(), &mut storage).unwrap();
        let held = Machine {
            held_ports: &[443],
            ..machine()
        };
        assert_eq!(
            manifest.admit(&held).unwrap_err().refusal,
            Refusal::HeldPort(443)
        );
    }

    #[test]
    fn capabilities_setuid_devices_and_namespaces_have_no_key() {
        for key in [
            "capabilities",
            "ambient-capabilities",
            "setuid",
            "user",
            "group",
            "devices",
            "namespaces",
        ] {
            refused_with(
                &edit(FORGE, "pids-max=64", &format!("pids-max=64\n{key}=x")),
                Refusal::UnknownKey(key),
            );
        }
        refused_with(
            &edit(FORGE, "mode=0711", "mode=4711"),
            Refusal::ModeBits(0o4711),
        );
        refused_with(
            &edit(FORGE, "mode=0711", "mode=1777"),
            Refusal::ModeBits(0o1777),
        );
        refused_with(
            &edit(FORGE, "mode=0711", "mode=0731"),
            Refusal::ModeBits(0o731),
        );
        refused_with(
            &edit(FORGE, "mode=0711", "mode=0713"),
            Refusal::ModeBits(0o713),
        );
        for bad in ["711", "07111", "0811", "u=rwx"] {
            refused_with(
                &edit(FORGE, "mode=0711", &format!("mode={bad}")),
                Refusal::Mode(bad),
            );
        }
    }

    #[test]
    fn each_service_stands_alone() {
        let after =
            "after=netup,forge-db\nrequires=forge-db\nrestart=always\n\n[unit forge-primary]";
        for (dependency, want) in [
            ("mta-db", Refusal::Dependency("mta-db")),
            ("bootsuccess", Refusal::Dependency("bootsuccess")),
            ("healthwatch", Refusal::Dependency("healthwatch")),
            ("sshd", Refusal::Dependency("sshd")),
            ("forge-nothing", Refusal::UndeclaredUnit("forge-nothing")),
            ("forge-prepare", Refusal::SelfDependency("forge-prepare")),
        ] {
            let text = edit(
                FORGE,
                after,
                &after.replacen("netup,forge-db", &format!("netup,{dependency}"), 1),
            );
            refused_with(&text, want);
        }
        refused_with(
            &edit(
                FORGE,
                "requires=td-firstboot\n",
                "requires=td-firstboot,forge-prepare\n",
            ),
            Refusal::DependencyCycle("forge-db"),
        );
        refused_with(
            &edit(FORGE, "after=netup,td-firstboot", "after=netup,netup"),
            Refusal::DuplicateWord("netup"),
        );
        refused_with(
            &edit(
                FORGE,
                "after=netup,td-firstboot",
                "after=netup,,td-firstboot",
            ),
            Refusal::UnitName(""),
        );
        let mut storage = Storage::new();
        let manifest = parse(FORGE.as_bytes(), &mut storage).unwrap();
        let held = Machine {
            held_units: &["forge-db"],
            ..machine()
        };
        assert_eq!(
            manifest.admit(&held).unwrap_err().refusal,
            Refusal::HeldUnit("forge-db")
        );
        let held = Machine {
            held_runtime_dirs: &["td-forge"],
            ..machine()
        };
        assert_eq!(
            manifest.admit(&held).unwrap_err().refusal,
            Refusal::HeldRuntimeDir("td-forge")
        );
    }

    #[test]
    fn names_follow_the_service_rules() {
        for bad in [
            "Forge",
            "1forge",
            "forge_x",
            "-forge",
            "",
            "f".repeat(MAX_NAME + 1).as_str(),
        ] {
            let text = edit(FORGE, "name=forge", &format!("name={bad}"));
            let error = refusal(&text);
            let want = if bad.is_empty() {
                Refusal::EmptyValue("name")
            } else {
                Refusal::ServiceName(bad)
            };
            assert_eq!(error.refusal, want);
        }
        refused_with(
            &edit(FORGE, "[unit forge-db]", "[unit db]"),
            Refusal::UnitPrefix("db"),
        );
        refused_with(
            &edit(FORGE, "[unit forge-db]", "[unit forge-]"),
            Refusal::UnitPrefix("forge-"),
        );
        refused_with(
            &edit(FORGE, "[unit forge-db]", "[unit forgedb]"),
            Refusal::UnitPrefix("forgedb"),
        );
        refused_with(
            &edit(FORGE, "[unit forge-db]", "[unit forge_db]"),
            Refusal::UnitName("forge_db"),
        );
        let td = FORGE
            .replace("name=forge", "name=td")
            .replace("[unit forge-", "[unit td-");
        refused_with(
            &edit(&td, "[unit td-db]", "[unit td-firstboot]"),
            Refusal::HeldUnit("td-firstboot"),
        );
        let long = format!("forge-{}", "x".repeat(MAX_UNIT_NAME));
        refused_with(
            &edit(FORGE, "[unit forge-db]", &format!("[unit {long}]")),
            Refusal::UnitName(&long),
        );
        refused_with(
            &edit(FORGE, "[unit forge-prepare]", "[unit forge-db]"),
            Refusal::DuplicateName("forge-db"),
        );
        refused_with(
            &edit(FORGE, "[account td-git]", "[account td_git]"),
            Refusal::Name("td_git"),
        );
        refused_with(
            &edit(FORGE, "[state acme]", "[state ../acme]"),
            Refusal::Name("../acme"),
        );
        refused_with(
            &edit(
                FORGE,
                "[runtime-dir td-review-web]",
                "[runtime-dir td-forge]",
            ),
            Refusal::DuplicateName("td-forge"),
        );
        refused_with(
            &edit(FORGE, "config=operator-keys", "config=Operator-keys"),
            Refusal::Name("Operator-keys"),
        );
        refused_with(
            &edit(FORGE, " known-hosts review", " known-hosts review primary"),
            Refusal::DuplicateWord("primary"),
        );
    }

    #[test]
    fn versions_and_values_are_canonical_and_bounded() {
        refused_with(
            &edit(FORGE, "interface=1", "interface=2"),
            Refusal::InterfaceTooNew {
                declared: 2,
                supported: 1,
            },
        );
        for bad in ["0", "01", "-1", "x"] {
            refused_with(
                &edit(FORGE, "interface=1", &format!("interface={bad}")),
                Refusal::Interface(bad),
            );
        }
        let mut storage = Storage::new();
        let manifest = parse(FORGE.as_bytes(), &mut storage).unwrap();
        let old = Machine {
            interface: 0,
            ..machine()
        };
        assert_eq!(
            manifest.admit(&old).unwrap_err().refusal,
            Refusal::InterfaceTooNew {
                declared: 1,
                supported: 0
            }
        );
        for bad in ["-1", "012", "1.0", "18446744073709551616"] {
            refused_with(
                &edit(FORGE, "state-version=12", &format!("state-version={bad}")),
                Refusal::StateVersion(bad),
            );
        }
        let mut storage = Storage::new();
        let zero = edit(FORGE, "state-version=12", "state-version=0");
        assert_eq!(
            parse(zero.as_bytes(), &mut storage)
                .unwrap()
                .service()
                .state_version,
            0
        );
        for bad in ["0", "3601", "09", "1m"] {
            refused_with(
                &edit(
                    FORGE,
                    "install-timeout=900",
                    &format!("install-timeout={bad}"),
                ),
                Refusal::Seconds(bad),
            );
        }
        for bad in ["0", "0M", "64MB", "1.5G", "17179869184G"] {
            refused_with(
                &edit(FORGE, "memory-max=256M", &format!("memory-max={bad}")),
                Refusal::Bytes(bad),
            );
        }
        refused_with(
            &edit(FORGE, "pids-max=64", "pids-max=0"),
            Refusal::Count("0"),
        );
        refused_with(
            &edit(FORGE, "cpu-weight=100", "cpu-weight=10001"),
            Refusal::Weight("10001"),
        );
        refused_with(
            &edit(
                FORGE,
                "restart=always\nafter=netup,td-firstboot",
                "restart=sometimes\nafter=netup,td-firstboot",
            ),
            Refusal::Restart("sometimes"),
        );
        refused_with(
            &edit(
                FORGE,
                "type=daemon\naccount=td-review-https",
                "type=timer\naccount=td-review-https",
            ),
            Refusal::Type("timer"),
        );
    }

    #[test]
    fn keys_must_fit_the_unit_type() {
        refused_with(
            &edit(MTA, "timeout=1800", "timeout=1800\nrestart=always"),
            Refusal::NotForType("restart"),
        );
        refused_with(
            &edit(MTA, "timeout=1800", "timeout=1800\nready=bin/td-mta ready"),
            Refusal::NotForType("ready"),
        );
        refused_with(
            &edit(MTA, "timeout=1800", "timeout=1800\nlisten=[::]:587"),
            Refusal::NotForType("listen"),
        );
        refused_with(
            &edit(FORGE, "stop-timeout=20", "stop-timeout=20\ntimeout=30"),
            Refusal::NotForType("timeout"),
        );
        refused_with(
            &edit(FORGE, "pids-max=64", "pids-max=64\nready-timeout=30"),
            Refusal::ReadyTimeoutWithoutReady,
        );
        for (key, line) in [
            ("type", "type=daemon\naccount=td-review-https\n"),
            ("account", "account=td-review-https\n"),
            ("exec", "exec=bin/td-forge appliance review-https\n"),
        ] {
            refused_with(
                &edit(
                    FORGE,
                    line,
                    if key == "type" {
                        "account=td-review-https\n"
                    } else {
                        ""
                    },
                ),
                Refusal::MissingKey(key),
            );
        }
    }

    #[test]
    fn service_fields_are_required_and_checked() {
        for key in ["name=forge\n", "interface=1\n", "state-version=12\n"] {
            let missing = key.split('=').next().unwrap();
            let text = edit(FORGE, key, "");
            let error = refusal(&text);
            assert_eq!(error.refusal, Refusal::MissingKey(missing));
            assert_eq!(error.line, 2);
        }
        refused_with(
            &edit(FORGE, "restore=bin/td-forge appliance restore\n", ""),
            Refusal::BackupWithoutRestore,
        );
        refused_with(
            &edit(FORGE, "backup=bin/td-forge appliance backup\n", ""),
            Refusal::BackupWithoutRestore,
        );
        refused_with(
            &edit(
                FORGE,
                "exec=bin/td-forge appliance prepare",
                "exec=/bin/sh -c 'id'",
            ),
            Refusal::Program("/bin/sh"),
        );
        refused_with(
            &edit(
                FORGE,
                "exec=bin/td-forge appliance prepare",
                "exec='bin/td-forge'",
            ),
            Refusal::Program("'bin/td-forge'"),
        );
        for (old, new) in [
            ("owner=td-git\nmode=0711", "mode=0711"),
            ("owner=td-git\nmode=0711", "owner=td-git"),
        ] {
            let missing = if new == "mode=0711" { "owner" } else { "mode" };
            refused_with(&edit(FORGE, old, new), Refusal::MissingKey(missing));
        }
        refused_with(
            &edit(FORGE, "owner=td-git\nmode=0711", "owner=nobody\nmode=0711"),
            Refusal::UndeclaredAccount("nobody"),
        );
        refused_with(
            &edit(FORGE, "group=td-review-https", "group=nobody"),
            Refusal::UndeclaredAccount("nobody"),
        );
        // A runtime and a state directory are different paths and may
        // share a name.
        let mut storage = Storage::new();
        let shared = edit(FORGE, "[state acme]", "[state td-forge]");
        parse(shared.as_bytes(), &mut storage).unwrap();
        for bad in ["forge-DB", "forge_db", "../bad", "forge db"] {
            refused_with(
                &edit(
                    FORGE,
                    "after=netup,td-firstboot",
                    &format!("after=netup,{bad}"),
                ),
                Refusal::UnitName(bad),
            );
        }
        refused_with(
            &edit(FORGE, "image-tools=/bin/git", "image-tools=/usr/bin/git"),
            Refusal::ImageTool("/usr/bin/git"),
        );
        refused_with(
            &edit(
                FORGE,
                "image-tools=/bin/git",
                "image-tools=/bin/../sbin/git",
            ),
            Refusal::ImageTool("/bin/../sbin/git"),
        );
        refused_with(
            &edit(
                FORGE,
                "image-tools=/bin/git",
                "image-tools=/bin/td-login /bin/git",
            ),
            Refusal::ImpliedTool,
        );
        refused_with(
            &edit(
                FORGE,
                "image-tools=/bin/git",
                "image-tools=/bin/ssh /bin/git",
            ),
            Refusal::DuplicateWord("/bin/ssh"),
        );
        refused_with(
            &edit(FORGE, "ssh=operator-keys", "ssh=keys"),
            Refusal::UndeclaredConfig("keys"),
        );
        refused_with(
            &edit(
                FORGE,
                "condition=config/review\nexec=bin/td-forge appliance review-scgi",
                "condition=/var/lib/td/forge-review\nexec=bin/td-forge appliance review-scgi",
            ),
            Refusal::Condition("/var/lib/td/forge-review"),
        );
        refused_with(
            &edit(
                FORGE,
                "condition=config/review\nexec=bin/td-forge appliance review-scgi",
                "condition=config/nope\nexec=bin/td-forge appliance review-scgi",
            ),
            Refusal::Condition("config/nope"),
        );
    }

    #[test]
    fn structure_is_strict() {
        let text = edit(
            FORGE,
            "state-version=12",
            "state-version=12\nstate-version=13",
        );
        let error = refusal(&text);
        assert_eq!(
            (error.line, error.refusal),
            (6, Refusal::DuplicateKey("state-version"))
        );
        refused_with(
            &edit(
                FORGE,
                "# The forge's bundle manifest.\n[service]",
                "[account x]\n[service]",
            ),
            Refusal::ServiceNotFirst,
        );
        refused_with(&format!("{FORGE}\n[service]\n"), Refusal::DuplicateService);
        refused_with(
            &edit(FORGE, "[state acme]", "[account late]\n[state acme]"),
            Refusal::OutOfOrder("account"),
        );
        refused_with(
            &format!("{FORGE}\n[state late]\nowner=td-git\nmode=0700\n"),
            Refusal::OutOfOrder("state"),
        );
        refused_with(
            &edit(FORGE, "# The forge's", "name=x\n# The forge's"),
            Refusal::KeyOutsideStanza("name"),
        );
        refused_with(
            &edit(FORGE, "pids-max=64", "pids-max 64"),
            Refusal::NotKeyValue,
        );
        refused_with(
            &edit(FORGE, "pids-max=64", "pids-max="),
            Refusal::EmptyValue("pids-max"),
        );
        for header in [
            "[service",
            "[services]",
            "[unit]",
            "[timer forge-x]",
            "[service forge]",
        ] {
            refused_with(
                &edit(FORGE, "[unit forge-db]", header),
                Refusal::Header(header),
            );
        }
        refused_with(
            &edit(FORGE, "[unit forge-db]", "[unit  forge-db]"),
            Refusal::UnitName(" forge-db"),
        );
        refused_with("", Refusal::NoService);
        refused_with("# nothing\n", Refusal::NoService);
        let error = refusal(FORGE.split("[unit forge-db]").next().unwrap());
        assert_eq!(error.refusal, Refusal::NoUnits);
    }

    #[test]
    fn bytes_lines_and_counts_are_bounded() {
        for (byte, text) in [
            (b'\t', "pids-max=\t64"),
            (b'\r', "pids-max=64\r"),
            (0, "pids-max=6\x004"),
        ] {
            let text = edit(FORGE, "pids-max=64", text);
            let error = refusal(&text);
            assert_eq!(error.refusal, Refusal::Byte(byte));
        }
        let text = edit(FORGE, "pids-max=64", "pids-max=64é");
        let error = refusal(&text);
        assert_eq!(error.refusal, Refusal::Byte(0xc3));
        assert_eq!(
            error.line,
            FORGE
                .lines()
                .position(|line| line == "pids-max=64")
                .unwrap() as u32
                + 1
        );
        let long = format!("# {}\n", "x".repeat(MAX_LINE));
        refused_with(&format!("{long}{FORGE}"), Refusal::LineTooLong);
        let large = format!("{FORGE}{}", "#\n".repeat(MAX_BYTES / 2));
        refused_with(&large, Refusal::TooLarge);
        let mut units = String::new();
        for index in 0..=MAX_UNITS {
            units.push_str(&format!(
                "[unit forge-x{index}]\ntype=oneshot\naccount=td-git\nexec=bin/x\n"
            ));
        }
        refused_with(&format!("{FORGE}{units}"), Refusal::TooMany("unit"));
        let mut accounts = String::new();
        for index in 0..=MAX_ACCOUNTS {
            accounts.push_str(&format!("[account a{index}]\n"));
        }
        refused_with(
            &edit(
                FORGE,
                "[account td-git]",
                &format!("{accounts}[account td-git]"),
            ),
            Refusal::TooMany("account"),
        );
        let mut directories = String::new();
        for index in 0..=MAX_DIRECTORIES {
            directories.push_str(&format!("[state s{index}]\nowner=td-git\nmode=0700\n"));
        }
        refused_with(
            &edit(FORGE, "[state acme]", &format!("{directories}[state acme]")),
            Refusal::TooMany("state"),
        );
    }

    #[test]
    fn the_service_uid_range_lies_between_humans_and_applications() {
        assert_eq!((*SERVICE_UIDS.start(), *SERVICE_UIDS.end()), (50000, 59999));
        assert!(*SERVICE_UIDS.end() < 65536);
    }

    /// Malformed input never panics: every truncation and a deterministic
    /// stream of byte mutations either parses or refuses.
    #[test]
    fn malformed_input_refuses_without_panicking() {
        let base = FORGE.as_bytes();
        for end in 0..base.len() {
            let mut storage = Storage::new();
            if let Err(error) = parse(&base[..end], &mut storage) {
                let _ = error.to_string();
            }
        }
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        const ALPHABET: &[u8] = b"[]=,# \n:/.-019az'\\\t\x00\xff";
        for _ in 0..4000 {
            let mut bytes = base.to_vec();
            for _ in 0..1 + next() % 4 {
                let at = (next() % bytes.len() as u64) as usize;
                let byte = ALPHABET[(next() % ALPHABET.len() as u64) as usize];
                match next() % 3 {
                    0 => bytes[at] = byte,
                    1 => bytes.insert(at, byte),
                    _ => {
                        bytes.remove(at);
                    }
                }
            }
            let mut storage = Storage::new();
            match parse(&bytes, &mut storage) {
                Ok(manifest) => {
                    let _ = manifest.admit(&machine());
                }
                Err(error) => {
                    let _ = error.to_string();
                }
            }
        }
    }

    #[test]
    fn programs_are_every_command_s_program() {
        let mut storage = Storage::new();
        let manifest = parse(FORGE.as_bytes(), &mut storage).unwrap();
        let programs: Vec<&str> = manifest.programs().collect();
        // backup, restore, eight exec and one ready.
        assert_eq!(programs.len(), 11);
        assert!(programs.iter().all(|program| *program == "bin/td-forge"));
        let mut storage = Storage::new();
        let manifest = parse(MTA.as_bytes(), &mut storage).unwrap();
        assert!(manifest
            .programs()
            .any(|program| program == "bin/td-db-server"));
    }

    const ET_EXEC: u16 = 2;
    const ET_DYN: u16 = 3;
    const DF_1_PIE: u64 = 0x0800_0000;

    /// A minimal ELF64: a header, a program header table, an optional
    /// `PT_INTERP` and a `PT_DYNAMIC` holding `dynamic` and a `DT_NULL`.
    fn elf(kind: u16, interp: bool, dynamic: &[(u64, u64)]) -> Vec<u8> {
        let phnum = 1 + usize::from(interp);
        let dynamic_at = 64 + 56 * phnum;
        let mut entries = dynamic.to_vec();
        entries.push((0, 0));
        let mut bytes = vec![0u8; dynamic_at + 16 * entries.len()];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 2;
        bytes[5] = 1;
        bytes[6] = 1;
        bytes[0x12..0x14].copy_from_slice(&62u16.to_le_bytes());
        bytes[0x14..0x18].copy_from_slice(&1u32.to_le_bytes());
        bytes[0x10..0x12].copy_from_slice(&kind.to_le_bytes());
        bytes[0x20..0x28].copy_from_slice(&64u64.to_le_bytes());
        bytes[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
        bytes[0x38..0x3a].copy_from_slice(&(phnum as u16).to_le_bytes());
        let mut header = |index: usize, kind: u32, offset: usize, size: usize| {
            let at = 64 + 56 * index;
            bytes[at..at + 4].copy_from_slice(&kind.to_le_bytes());
            bytes[at + 8..at + 16].copy_from_slice(&(offset as u64).to_le_bytes());
            bytes[at + 32..at + 40].copy_from_slice(&(size as u64).to_le_bytes());
        };
        header(0, 2, dynamic_at, 16 * entries.len());
        if interp {
            header(1, 3, 0, 4);
        }
        for (index, (tag, value)) in entries.iter().enumerate() {
            let at = dynamic_at + 16 * index;
            bytes[at..at + 8].copy_from_slice(&tag.to_le_bytes());
            bytes[at + 8..at + 16].copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn only_a_static_pie_is_a_bundle_executable() {
        let pie = elf(ET_DYN, false, &[(0x1e, 8), (0x6fff_fffb, DF_1_PIE | 1)]);
        assert_eq!(static_pie(&pie), Ok(()));
        let refused = [
            (b"#!/bin/sh\n".to_vec(), ElfRefusal::Malformed),
            (pie[..0x30].to_vec(), ElfRefusal::Malformed),
            (
                elf(ET_DYN, true, &[(0x6fff_fffb, DF_1_PIE)]),
                ElfRefusal::Interpreter,
            ),
            (
                elf(ET_DYN, false, &[(1, 1), (0x6fff_fffb, DF_1_PIE)]),
                ElfRefusal::Needed,
            ),
            (
                elf(ET_DYN, false, &[(15, 1), (0x6fff_fffb, DF_1_PIE)]),
                ElfRefusal::RunPath,
            ),
            (
                elf(ET_DYN, false, &[(29, 1), (0x6fff_fffb, DF_1_PIE)]),
                ElfRefusal::RunPath,
            ),
            (elf(ET_EXEC, false, &[]), ElfRefusal::FixedAddress),
            (elf(1, false, &[]), ElfRefusal::Kind(1)),
            (
                elf(ET_DYN, false, &[(0x6fff_fffb, 1)]),
                ElfRefusal::SharedObject,
            ),
            (elf(ET_DYN, false, &[]), ElfRefusal::SharedObject),
        ];
        for (bytes, refusal) in refused {
            assert_eq!(static_pie(&bytes), Err(refusal));
            assert!(!refusal.to_string().is_empty());
        }
        // A DT_NEEDED after DT_NULL is not an entry.
        let mut ended = elf(ET_DYN, false, &[(0x6fff_fffb, DF_1_PIE), (0, 0), (1, 1)]);
        assert_eq!(static_pie(&ended), Ok(()));
        // A dynamic segment past the file's end.
        let at = 64 + 32;
        ended[at..at + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(static_pie(&ended), Err(ElfRefusal::Malformed));
        // Not an x86-64 ELF of the current version.
        for (at, value) in [(6, 2u8), (0x12, 183), (0x14, 0)] {
            let mut other = pie.clone();
            other[at] = value;
            assert_eq!(static_pie(&other), Err(ElfRefusal::Malformed));
        }
        // A dynamic segment of partial entries, or without DT_NULL.
        let size_at = 64 + 32;
        let size = u64::from_le_bytes(pie[size_at..size_at + 8].try_into().unwrap());
        for size in [size - 8, size - 16] {
            let mut cut = pie.clone();
            cut[size_at..size_at + 8].copy_from_slice(&size.to_le_bytes());
            assert_eq!(static_pie(&cut), Err(ElfRefusal::Malformed));
        }
        // Every truncation parses or refuses without panicking.
        for end in 0..pie.len() {
            let _ = static_pie(&pie[..end]);
        }
    }

    #[test]
    fn the_schema_version_is_the_store_header_s() {
        assert_eq!(
            schema_version(include_bytes!("../../td-forge/forge.tdb")),
            Some(10)
        );
        assert_eq!(schema_version(b"store s version 12;"), Some(12));
        assert_eq!(
            schema_version(b"-- a comment\n\n\tstore s_1 version 7 ;\ntable"),
            Some(7)
        );
        for refused in [
            &b""[..],
            b"store s version 0;",
            b"store s version 07;",
            b"store s version 7",
            b"store 1s version 7;",
            b"store s versions 7;",
            b"role r; store s version 7;",
            b"store s version -7;",
        ] {
            assert_eq!(schema_version(refused), None, "{refused:?}");
        }
    }

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const OUTPUT: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

    #[test]
    fn provenance_round_trips_with_its_claims() {
        let report = "members\t3\nunmarked\t3\naudited-seeds\t9\n\
                      upstream-rust\tdist\trust-toolchain\n";
        let claims = ClaimLines(report).to_string();
        assert_eq!(
            claims,
            "claim=members 3\nclaim=unmarked 3\nclaim=audited-seeds 9\n\
             claim=upstream-rust dist rust-toolchain\n"
        );
        let written = Provenance {
            service: "forge",
            recipe: "forge-bundle",
            version: "0.1.0",
            output: OUTPUT,
            commit: COMMIT,
            clean: false,
            claims: &claims,
        };
        let text = written.to_string();
        assert!(text.starts_with("format=1\nservice=forge\nrecipe=forge-bundle\n"));
        assert!(text.contains("\ntree=dirty\nclaim=members 3\n"));
        let read = parse_provenance(text.as_bytes()).unwrap();
        assert_eq!(read, written);
        assert_eq!(
            read.claims().collect::<Vec<_>>(),
            [
                "members 3",
                "unmarked 3",
                "audited-seeds 9",
                "upstream-rust dist rust-toolchain"
            ]
        );
        let bare = Provenance {
            claims: "",
            clean: true,
            ..written
        };
        assert_eq!(parse_provenance(bare.to_string().as_bytes()), Ok(bare));
    }

    #[test]
    fn provenance_is_refused_by_line() {
        let good = Provenance {
            service: "forge",
            recipe: "forge-bundle",
            version: "0.1.0",
            output: OUTPUT,
            commit: COMMIT,
            clean: true,
            claims: "claim=members 3\n",
        }
        .to_string();
        let cases: &[(&str, &str, u32)] = &[
            ("format=1", "format=2", 1),
            ("service=forge", "service=Forge", 2),
            ("recipe=forge-bundle", "recipe=forge", 3),
            ("version=0.1.0", "version=0.1 0", 4),
            ("version=0.1.0", "version=", 4),
            (OUTPUT, &OUTPUT[1..], 5),
            (COMMIT, "0123456789ABCDEF0123456789ABCDEF01234567", 6),
            ("tree=clean", "tree=maybe", 7),
            ("claim=members 3", "claim=", 8),
            ("claim=members 3", "members 3", 8),
            ("tree=clean\n", "", 7),
        ];
        for (from, to, line) in cases {
            let text = good.replacen(from, to, 1);
            let error = parse_provenance(text.as_bytes()).unwrap_err();
            assert_eq!(error.line, *line, "{text}: {error}");
        }
        for (text, line) in [
            (good.trim_end().to_string(), 0),
            (good.replacen('3', "\t", 1), 0),
            (good.clone() + "\n", 9),
        ] {
            assert_eq!(parse_provenance(text.as_bytes()).unwrap_err().line, line);
        }
    }

    /// A fixed buffer, so the renderer's own refusal of a full one shows.
    struct Fixed<const N: usize> {
        bytes: [u8; N],
        len: usize,
    }

    impl<const N: usize> fmt::Write for Fixed<N> {
        fn write_str(&mut self, part: &str) -> fmt::Result {
            let end = self.len.checked_add(part.len()).ok_or(fmt::Error)?;
            self.bytes
                .get_mut(self.len..end)
                .ok_or(fmt::Error)?
                .copy_from_slice(part.as_bytes());
            self.len = end;
            Ok(())
        }
    }

    impl<const N: usize> Fixed<N> {
        fn new() -> Self {
            Fixed {
                bytes: [0; N],
                len: 0,
            }
        }

        fn text(&self) -> &str {
            core::str::from_utf8(&self.bytes[..self.len]).unwrap()
        }
    }

    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// Each unit becomes td-svc's stanza: its programs by their versioned
    /// path through td-login as its account (`exec-as` for the SSH entry
    /// account, `exec-service-as` otherwise), after `services-prepare`,
    /// with a leaf stop and its own log; the service's runtime directories
    /// head its section.
    #[test]
    fn a_manifest_renders_its_section_of_the_bundle_table() {
        let mut storage = Storage::new();
        let manifest = parse(FORGE.as_bytes(), &mut storage).unwrap();
        let mut out = Fixed::<16384>::new();
        manifest.render(DIGEST, &mut out).unwrap();
        let text = out.text();
        let tree = format!("/var/opt/forge/bundles/{DIGEST}");
        let head = format!(
            "[bundle forge]\ninterface=1\ndigest={DIGEST}\n\
             runtime-dir=td-forge td-git - 0700\n\
             runtime-dir=td-publish td-publish td-git 2750\n\
             runtime-dir=td-review-web td-git td-review-https 2710\n\n"
        );
        assert!(text.starts_with(&head), "{text}");
        let database = format!(
            "\n[forge-db]\ntype=daemon\n\
             exec=/bin/td-login exec-as td-git -- {tree}/bin/td-forge appliance database\n\
             ready=/bin/td-login exec-as td-git -- {tree}/bin/td-forge appliance database-ready\n\
             ready-timeout=600\nrestart=always\n\
             after=services-prepare,netup,td-firstboot\nrequires=services-prepare,td-firstboot\n\
             stop=leaf\nlog=/var/log/svc/forge-db.log\n"
        );
        assert!(text.contains(&database), "{text}");
        let gateway = format!(
            "\n[forge-review-https]\ntype=daemon\n\
             exec=/bin/td-login exec-service-as td-review-https -- {tree}/bin/td-forge appliance review-https\n\
             stop-timeout=20\ncpu-weight=100\nmemory-max=268435456\npids-max=64\n\
             restart=always\nafter=services-prepare,netup\nrequires=services-prepare\n\
             condition-path=/var/opt/forge/config/review\n\
             listen=0.0.0.0:80 0.0.0.0:443\n\
             stop=leaf\nlog=/var/log/svc/forge-review-https.log\n"
        );
        assert!(text.ends_with(&gateway), "{text}");
        assert_eq!(text.matches("\n[forge-").count(), 8);
        assert_eq!(text.matches("stop=leaf\n").count(), 8);
        assert!(!text.contains("[state") && !text.contains("acme"));
    }

    #[test]
    fn rendering_refuses_a_malformed_digest_and_a_full_buffer() {
        let mut storage = Storage::new();
        let manifest = parse(FORGE.as_bytes(), &mut storage).unwrap();
        for digest in ["", &DIGEST[1..], &DIGEST.to_uppercase(), "../../../../etc"] {
            let mut out = Fixed::<16384>::new();
            assert_eq!(manifest.render(digest, &mut out), Err(RenderError::Digest));
            assert_eq!(out.len, 0);
        }
        let mut small = Fixed::<64>::new();
        assert_eq!(manifest.render(DIGEST, &mut small), Err(RenderError::Write));
    }

    #[test]
    fn no_unit_may_take_the_base_unit_rendered_units_follow() {
        refused_with(
            &MTA.replace("mta", "services")
                .replace("[unit services-acme]", "[unit services-prepare]"),
            Refusal::HeldUnit("services-prepare"),
        );
    }
}
