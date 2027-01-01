//! The `ssh` client: connect, verify the host, authenticate, and run one
//! session channel.

use crate::client_config::{
    caller_uid, parse_port, LogLevel, Names, Options, Origin, RequestTty, Strict,
};
use crate::conn::{
    self, Conn, Credit, Event, EventReceiver, LocalWindow, Sink, WhenBroken, CHANNEL_MAX_PACKET,
    CHANNEL_WINDOW,
};
use crate::error::{
    diagnostic, diagnostic_args, peer_text, primary_output, set_terminal_raw, Error, Patient,
    Result,
};
use crate::kex::{Kex, KexEnvironment, RandomSource, Role, CIPHER, DEFAULT_KEX};
use crate::keyfile::{fingerprint_of_blob, PrivateKey, PrivateKeyFile};
use crate::known_hosts::{self, Lookup};
use crate::msg;
use crate::packet::{exchange_versions, PacketReader, PacketWriter, IDENTIFICATION, MAX_PACKET};
use crate::pattern::glob;
use crate::prompt::{host_key_question, Prompter};
use crate::reconnect::{
    asking, discard_typed, Chase, Keys, Lifeline, Lost, Modes, News, Reading, Step, ASK_AFTER,
    ATTEMPT_LIMIT, INTERRUPTED, PATIENCE, SETTLED,
};
use crate::sys;
use crate::wire::{Reader, Writer};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, Shutdown, TcpStream, ToSocketAddrs};
use std::os::fd::AsFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use td_encoding::{base64, from_base64};

pub const EXIT_FAILURE: i32 = 255;
const SESSION_CHANNEL: u32 = 0;
const WINDOW_POLL: Duration = Duration::from_millis(250);
pub(crate) const TICK: Duration = Duration::from_secs(1);
const DRAIN_POLL: Duration = Duration::from_millis(10);
/// A goodbye to a peer that stopped reading must not hold up the exit.
const FAREWELL_WRITE: Duration = Duration::from_secs(1);
/// Every session has a bound on one write, keepalive or no keepalive: a peer that
/// stops reading blocks the only thread that could notice anything else.
const SESSION_WRITE_LIMIT: Duration = Duration::from_secs(900);
/// What a core that frees itself takes after `~.` shut its socket, with room to spare.
const ESCAPE_LAST_RESORT: Duration = Duration::from_secs(3);
/// Chunks of typed input a shut window can hold back while `~.` is still looked for.
const ESCAPE_BACKLOG: usize = 256;
/// What fits one packet, whose bound is `MAX_PACKET`, with the framing and padding
/// of an `exec` request to spare (DESIGN.md section 6).
pub const MAX_REMOTE_COMMAND: usize = MAX_PACKET - 64;
const DEFAULT_ALIVE_COUNT: u32 = 3;
pub(crate) const DEFAULT_ESCAPE: u8 = b'~';
/// Far past the fifth of a second a poll of the terminal takes to end.
const KEYS_LAST_READ: Duration = Duration::from_secs(2);
/// Wrong answers to the host-key question before the connection is refused,
/// whichever source is answering.
const HOST_KEY_TRIES: u32 = 3;
/// Wrong passphrases for one identity before the next is tried.
const PASSPHRASE_TRIES: u32 = 3;

/// Everything the command line settled.
#[derive(Default)]
pub struct Invocation {
    pub options: Options,
    pub config_file: Option<PathBuf>,
    pub destination: String,
    /// Bytes, since a remote command need not be text.
    pub command: Option<Vec<u8>>,
    pub identity_args: Vec<String>,
    pub stdin_null: bool,
    pub no_session: bool,
    pub force_tty: u8,
    pub no_tty: bool,
    pub dump_config: bool,
    pub verbosity: u8,
    pub quiet: bool,
    /// `-4` is `Some(false)` and `-6` `Some(true)`, the last one given deciding, as
    /// Git passes for `git fetch -4`.
    pub ipv6: Option<bool>,
}

/// Flags that take an argument, for parsing `-pPORT` and `-p PORT` alike.
const TAKES_VALUE: &[char] = &['F', 'i', 'l', 'o', 'p'];
/// `td-remote` passes it for a stock `ssh`'s sake: it disables X11, which td-ssh never
/// does. Its `-a` is `ForwardAgent no`, so a person's `ForwardAgent yes` reads.
const NO_OP_FLAGS: &[char] = &['x'];

pub enum Parsed {
    Run(Box<Invocation>),
    PrintAndExit(String),
}

/// An option or destination word, which must be text. Only the remote command
/// is carried as bytes.
fn text_argument(arg: &OsString) -> Result<&str> {
    arg.to_str()
        .ok_or_else(|| Error::refused(format!("argument is not UTF-8: {arg:?}")))
}

pub fn parse_args(admission: &td_alloc::Alloc, args: &[OsString]) -> Result<Parsed> {
    let mut invocation = Invocation::default();
    let mut index = 0usize;
    let mut destination: Option<String> = None;
    let mut command: Vec<&[u8]> = Vec::new();
    while let Some(arg) = args.get(index) {
        index += 1;
        // Options may follow the destination, up to the first command word.
        let starts_option = arg.as_bytes().first() == Some(&b'-') && arg.as_bytes() != b"-";
        if !command.is_empty() || !starts_option {
            place_positional(arg, &mut destination, &mut command, &mut invocation.options)?;
            continue;
        }
        if arg.as_bytes() == b"--" {
            for rest in args.get(index..).unwrap_or_default() {
                place_positional(
                    rest,
                    &mut destination,
                    &mut command,
                    &mut invocation.options,
                )?;
            }
            break;
        }
        let arg = text_argument(arg)?;
        let flags = arg.char_indices().skip(1);
        for (at, flag) in flags {
            if TAKES_VALUE.contains(&flag) {
                let attached = arg.get(at + flag.len_utf8()..).unwrap_or_default();
                let value = if attached.is_empty() {
                    let value = args
                        .get(index)
                        .ok_or_else(|| Error::refused(format!("option -{flag} needs a value")))?;
                    index += 1;
                    text_argument(value)?
                } else {
                    attached
                };
                apply_value_flag(admission, flag, value, &mut invocation)?;
                break;
            }
            match flag {
                '4' => invocation.ipv6 = Some(false),
                '6' => invocation.ipv6 = Some(true),
                'a' => invocation
                    .options
                    .apply_option(admission, "ForwardAgent=no")?,
                'G' => invocation.dump_config = true,
                'n' => invocation.stdin_null = true,
                'N' => invocation.no_session = true,
                'q' => invocation.quiet = true,
                't' => invocation.force_tty = invocation.force_tty.saturating_add(1),
                'T' => invocation.no_tty = true,
                'v' => invocation.verbosity = invocation.verbosity.saturating_add(1),
                'V' => return Ok(Parsed::PrintAndExit(format!("{IDENTIFICATION}\n"))),
                other if NO_OP_FLAGS.contains(&other) => {}
                other => return Err(Error::refused(format!("unknown option -- {other}"))),
            }
        }
    }
    invocation.destination = destination.ok_or_else(|| {
        Error::refused("usage: ssh [-46aGNnqTtVvx] [-F file] [-i identity] [-l user] [-o option] [-p port] destination [command...]")
    })?;
    if !command.is_empty() {
        invocation.command = Some(command.join(&b' '));
    }
    Ok(Parsed::Run(Box::new(invocation)))
}

fn place_positional<'a>(
    arg: &'a OsString,
    destination: &mut Option<String>,
    command: &mut Vec<&'a [u8]>,
    options: &mut Options,
) -> Result<()> {
    if destination.is_none() {
        let text = text_argument(arg)?;
        // Its user and port count here: an option after it comes too late. One that
        // does not parse is refused where it is used.
        if let Ok((user, _, port)) = parse_destination(text) {
            options.user = options.user.take().or(user);
            options.port = options.port.or(port);
        }
        *destination = Some(text.to_string());
    } else {
        command.push(arg.as_bytes());
    }
    Ok(())
}

fn apply_value_flag(
    admission: &td_alloc::Alloc,
    flag: char,
    value: &str,
    invocation: &mut Invocation,
) -> Result<()> {
    match flag {
        'F' => invocation.config_file = Some(PathBuf::from(value)),
        'i' => invocation.identity_args.push(value.to_string()),
        // As `-o User` and `-o Port`: the first obtained stands, so a later one is
        // not even looked at, as OpenSSH does not.
        'l' => {
            invocation
                .options
                .user
                .get_or_insert_with(|| value.to_string());
        }
        'o' => invocation.options.apply_option(admission, value)?,
        'p' => {
            if invocation.options.port.is_none() {
                invocation.options.port = Some(
                    parse_port(value)
                        .ok_or_else(|| Error::refused(format!("Bad port '{value}'")))?,
                );
            }
        }
        _ => return Err(Error::refused(format!("unknown option -- {flag}"))),
    }
    Ok(())
}

/// `ssh://[user@]host[:port]`, `user@host`, or `host`.
fn parse_destination(destination: &str) -> Result<(Option<String>, String, Option<u16>)> {
    if let Some(rest) = destination.strip_prefix("ssh://") {
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let (user, host_port) = split_user(rest);
        let (host, port) = match host_port.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') || host.ends_with(']') => {
                let parsed =
                    parse_port(port).ok_or_else(|| Error::refused(format!("Bad port '{port}'")))?;
                (host, Some(parsed))
            }
            _ => (host_port, None),
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        return Ok((user, checked_host(host)?, port));
    }
    let (user, host) = split_user(destination);
    Ok((user, checked_host(host)?, None))
}

/// The destination as everything after the command line sees it. Lowercased
/// once, as OpenSSH does, since an HMAC over `HOST` would miss a pin for `host`.
fn lowered_destination(destination: &str) -> Result<(Option<String>, String, Option<u16>)> {
    let (user, host, port) = parse_destination(destination)?;
    Ok((user, host.to_ascii_lowercase(), port))
}

/// `HostName` as a connection and a host-key lookup use it, lowered for the
/// same reason as the destination.
fn target_host(options: &Options, original_host: &str) -> String {
    options
        .hostname
        .as_deref()
        .map_or_else(
            || original_host.to_string(),
            |name| name.replace("%h", original_host),
        )
        .to_ascii_lowercase()
}

fn split_user(text: &str) -> (Option<String>, &str) {
    match text.rsplit_once('@') {
        Some((user, host)) => (Some(user.to_string()), host),
        None => (None, text),
    }
}

/// OpenSSH's `valid_hostname`: what a shell or a `known_hosts` pattern could read
/// as something else, with `*` and `?` for the patterns. A comma would make a
/// plain pin two hosts.
const HOST_REFUSED: &str = "'`\"$\\;&<>|(){},*?";

/// A destination is never an option or a shell of its own: git passes
/// user-supplied hosts, and a leading dash has been an injection route before.
fn checked_host(host: &str) -> Result<String> {
    if host.is_empty()
        || host.starts_with('-')
        || host
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || HOST_REFUSED.contains(c))
    {
        return Err(Error::refused(format!(
            "hostname contains invalid characters: {host:?}"
        )));
    }
    Ok(host.to_string())
}

#[derive(Clone, Copy)]
pub struct Logger {
    level: LogLevel,
}

impl Logger {
    pub fn debug(&self, text: &str) {
        if self.level >= LogLevel::Debug {
            diagnostic(&format!("debug1: {text}"));
        }
    }

    pub fn info(&self, text: &str) {
        if self.level >= LogLevel::Info {
            diagnostic(text);
        }
    }

    pub(crate) fn info_args(&self, text: std::fmt::Arguments<'_>) {
        if self.level >= LogLevel::Info {
            diagnostic_args(text);
        }
    }

    pub(crate) fn debug_args(&self, text: std::fmt::Arguments<'_>) {
        if self.level >= LogLevel::Debug {
            diagnostic_args(format_args!("debug1: {text}"));
        }
    }

    pub fn error(&self, text: &str) {
        if self.level >= LogLevel::Error {
            diagnostic(text);
        }
    }
}

/// Answers `KexEnvironment` for the client, pinning the first host key.
struct ClientEnv<'a> {
    admission: &'a td_alloc::Alloc,
    random: RandomSource<File>,
    check: HostCheck,
    pinned: Option<Vec<u8>>,
    /// The key this session's first connection verified, for one after it.
    first: Option<Vec<u8>>,
}

impl KexEnvironment for ClientEnv<'_> {
    fn admission(&self) -> &td_alloc::Alloc {
        self.admission
    }
    fn random(&mut self, out: &mut [u8]) -> Result<()> {
        self.random.fill(out)
    }

    fn host_key_blob(&mut self) -> Result<Vec<u8>> {
        Err(Error::protocol("the client holds no host key"))
    }

    fn sign(
        &mut self,
        _hash: &crate::kex::ExchangeHash,
        _transcript: &crate::kex::Transcript<'_>,
    ) -> Result<Vec<u8>> {
        Err(Error::protocol("the client holds no host key"))
    }

    fn check_host_key(&mut self, blob: &[u8]) -> Result<()> {
        match &self.pinned {
            Some(pinned) if pinned.as_slice() == blob => Ok(()),
            Some(_) => Err(Error::protocol("host key changed during a rekey")),
            None => {
                match &self.first {
                    Some(first) => self.check.check_again(blob, first)?,
                    None => self.check.check(blob)?,
                }
                self.pinned = Some(td_alloc::copy_vec(self.admission, blob).inspect_err(|_| {
                    self.check.accepted = None;
                })?);
                Ok(())
            }
        }
    }

    fn host_key_verified(&mut self) {
        self.check.record_accepted();
    }
}

/// Across every file. `Corrupt` says where, for a message that can be acted on.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Match,
    Revoked,
    Mismatch,
    Corrupt(String),
    Unknown,
}

#[derive(Default)]
struct KnownHostsFiles {
    user: Vec<PathBuf>,
    global: Vec<PathBuf>,
}

struct HostCheck {
    name: String,
    display_host: String,
    address: String,
    files: Arc<KnownHostsFiles>,
    strict: Strict,
    hash: bool,
    batch: bool,
    logger: Logger,
    /// A key accepted as new, waiting for its signature over this exchange.
    accepted: Option<(&'static str, String)>,
    /// Time at the question does not count against the setup's deadline.
    clock: SetupClock,
}

/// A file that is not there holds no pins. One that cannot be read may hold
/// any, so it must not count as empty.
fn read_known_hosts(path: &Path) -> Result<Vec<u8>> {
    match fs::read(path) {
        Ok(bytes) => Ok(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(Error::refused(format!(
            "Cannot read known hosts file {}: {error}",
            path.display()
        ))),
    }
}

fn other_key_warning(path: &Path, name: &str, other: &known_hosts::OtherKey) -> String {
    let fingerprint = from_base64(&other.key_b64)
        .map_or_else(|| "unknown".to_string(), |blob| fingerprint_of_blob(&blob));
    format!(
        "WARNING: {algorithm} key found for host {name}\nin {path}:{line}\n{algorithm} key fingerprint {fingerprint}.",
        algorithm = other.algorithm,
        path = path.display(),
        line = other.line,
    )
}

impl HostCheck {
    fn preferred_host_algorithms<'a>(
        &self,
        storage: &'a mut [&'static str; crate::signature::AVAILABLE.len()],
        enabled: &[&'static str],
    ) -> Result<&'a [&'static str]> {
        let mut pinned = [false; crate::signature::AVAILABLE.len()];
        for path in self.files.user.iter().chain(&self.files.global) {
            let bytes = read_known_hosts(path)?;
            for (&name, found) in enabled.iter().zip(&mut pinned) {
                if !*found {
                    *found = known_hosts::has_pin(&bytes, &self.name, name);
                }
            }
        }
        let mut ordered = storage.iter_mut();
        for preferred in [true, false] {
            for (&name, found) in enabled.iter().zip(pinned) {
                if found == preferred {
                    if let Some(slot) = ordered.next() {
                        *slot = name;
                    }
                }
            }
        }
        Ok(storage
            .get(..enabled.len().min(storage.len()))
            .unwrap_or_default())
    }

    /// The verdict across every file, and a warning for each pin in a key type
    /// td-ssh cannot compare, which matter only if the verdict is `Unknown`. A
    /// corrupt line says where it is in the verdict's own text.
    fn read_files(&self, algorithm: &str, key_b64: &str) -> Result<(Verdict, Vec<String>)> {
        let mut result = Verdict::Unknown;
        let mut warnings = Vec::new();
        for path in self.files.user.iter().chain(&self.files.global) {
            let bytes = read_known_hosts(path)?;
            match known_hosts::lookup(&bytes, &self.name, algorithm, key_b64) {
                Lookup::Revoked => return Ok((Verdict::Revoked, warnings)),
                Lookup::Match => {
                    result = Verdict::Match;
                }
                Lookup::Mismatch if result != Verdict::Match => {
                    match known_hosts::corrupt_pin(&bytes, &self.name, algorithm, key_b64) {
                        Some(line) if !matches!(result, Verdict::Mismatch) => {
                            result = Verdict::Corrupt(format!("{}:{line}", path.display()));
                        }
                        Some(_) => {}
                        None => result = Verdict::Mismatch,
                    }
                }
                _ => {}
            }
            for other in known_hosts::other_keys(&bytes, &self.name) {
                warnings.push(other_key_warning(path, &self.name, &other));
            }
        }
        Ok((result, warnings))
    }

    fn check(&mut self, blob: &[u8]) -> Result<()> {
        let algorithm = crate::signature::BorrowedMaterial::parse(blob)?.algorithm();
        let key_b64 = base64(blob);
        self.logger.debug_args(format_args!(
            "Server host key: {algorithm} {}",
            fingerprint_of_blob(blob)
        ));
        let found = self.read_files(algorithm, &key_b64)?;
        self.judge(blob, algorithm, &key_b64, found)
    }

    /// What `known_hosts` said of a key, once, so that every step goes by the same
    /// reading of it.
    fn judge(
        &mut self,
        blob: &[u8],
        algorithm: &'static str,
        key_b64: &str,
        (verdict, warnings): (Verdict, Vec<String>),
    ) -> Result<()> {
        match verdict {
            Verdict::Match => Ok(()),
            Verdict::Revoked => {
                self.logger
                    .error(&format!("Host key for {} was revoked.", self.name));
                Err(verification_failed())
            }
            Verdict::Corrupt(place) => {
                self.logger.error(&format!(
                    "The known_hosts line for {} at {place} is corrupt: it holds no key.\n\
                     Fix or remove that line of known_hosts to go on.",
                    self.name
                ));
                Err(verification_failed())
            }
            Verdict::Mismatch => {
                self.logger.error(&format!(
                    "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
                     @    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n\
                     @@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
                     The {} host key for {} is now {},\n\
                     which differs from the keys recorded in known_hosts.",
                    crate::signature::name(algorithm),
                    self.name,
                    fingerprint_of_blob(blob)
                ));
                Err(verification_failed())
            }
            Verdict::Unknown => {
                for warning in &warnings {
                    self.logger.info(warning);
                }
                if !warnings.is_empty() {
                    self.logger
                        .info("Keys of a different type are already known for this host.");
                }
                self.unknown(algorithm, key_b64, &fingerprint_of_blob(blob))
            }
        }
    }

    /// A later connection of the same session: whatever refuses a first one, and any
    /// key but the first one's, known_hosts notwithstanding. A person let that key in
    /// without its being recorded, or `known_hosts` lost it: nothing new is asked, and
    /// strict checking refuses.
    fn check_again(&mut self, blob: &[u8], first: &[u8]) -> Result<()> {
        let algorithm = crate::signature::BorrowedMaterial::parse(blob)?.algorithm();
        let key_b64 = base64(blob);
        match self.read_files(algorithm, &key_b64)? {
            (Verdict::Match, _) if blob == first => Ok(()),
            (Verdict::Unknown, _) if blob == first && self.strict != Strict::Yes => Ok(()),
            (verdict @ (Verdict::Match | Verdict::Unknown), _) if blob != first => {
                self.logger.info_args(format_args!(
                    "{} now has the host key {}, and this session began with {}.",
                    self.name,
                    fingerprint_of_blob(blob),
                    fingerprint_of_blob(first)
                ));
                Err(Error::refused(if verdict == Verdict::Match {
                    "Not reconnecting: known_hosts holds both keys, but another key can be another machine. Run ssh again to log in to it."
                } else {
                    "Not reconnecting: known_hosts does not hold the new key. Run ssh again to check it."
                }))
            }
            found => self.judge(blob, algorithm, &key_b64, found),
        }
    }

    fn unknown(&mut self, algorithm: &'static str, key_b64: &str, fingerprint: &str) -> Result<()> {
        let name = crate::signature::name(algorithm);
        match self.strict {
            Strict::Yes => {
                self.logger.error(&format!(
                    "No {name} host key is known for {} and you have requested strict checking.",
                    self.name
                ));
                Err(verification_failed())
            }
            Strict::AcceptNew | Strict::No => {
                self.accepted = Some((algorithm, key_b64.to_string()));
                Ok(())
            }
            Strict::Ask => {
                let question =
                    host_key_question(&self.display_host, &self.address, name, fingerprint);
                let prompter = Prompter::new(self.batch);
                let asked = Instant::now();
                let answer =
                    confirm_host_key(|| prompter.question(&question), fingerprint, &self.logger);
                self.clock.extend(asked.elapsed());
                answer?;
                self.accepted = Some((algorithm, key_b64.to_string()));
                Ok(())
            }
        }
    }

    /// The signature held, so what was accepted may be remembered.
    fn record_accepted(&mut self) {
        if let Some((algorithm, key_b64)) = self.accepted.take() {
            self.record(algorithm, &key_b64);
        }
    }

    fn record(&self, algorithm: &str, key_b64: &str) {
        let Some(path) = self.files.user.first() else {
            return;
        };
        let random = |salt: &mut [u8; 20]| -> io::Result<()> {
            File::open("/dev/random").and_then(|mut file| file.read_exact(salt))
        };
        let line = match line_to_record(&self.name, algorithm, key_b64, self.hash, random) {
            Ok(line) => line,
            Err(error) => {
                self.logger.error(&format!(
                    "Failed to add the host to the list of known hosts: hashing it: {error}"
                ));
                return;
            }
        };
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                let _ = fs::DirBuilder::new()
                    .recursive(true)
                    .mode_private()
                    .create(parent);
            }
        }
        match append_known_host(path, &line) {
            Ok(()) => self.logger.info(&format!(
                "Warning: Permanently added '{}' ({}) to the list of known hosts.",
                self.name,
                crate::signature::name(algorithm)
            )),
            Err(error) => self.logger.error(&format!(
                "Failed to add the host to the list of known hosts ({}): {error}",
                path.display()
            )),
        }
    }
}

/// What `HashKnownHosts` asked for or nothing: a line in the clear would hand a
/// reader of the file the very name hashing was to keep from it.
fn line_to_record(
    name: &str,
    algorithm: &str,
    key_b64: &str,
    hash: bool,
    random: impl FnOnce(&mut [u8; 20]) -> io::Result<()>,
) -> io::Result<String> {
    if !hash {
        return Ok(known_hosts::new_line(name, algorithm, key_b64, None));
    }
    let mut salt = [0u8; 20];
    random(&mut salt)?;
    Ok(known_hosts::new_line(name, algorithm, key_b64, Some(&salt)))
}

/// Appends a whole line, ending the file's last one first if it lacks a newline:
/// otherwise the new entry merges into it and neither is a pin.
fn append_known_host(path: &Path, line: &str) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .read(true)
        .create(true)
        .append(true)
        .mode(0o644)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return file.write_all(line.as_bytes());
    }
    file.lock()?;
    let inode = file.metadata()?;
    let writer = OpenOptions::new().write(true).open(path)?;
    let target = writer.metadata()?;
    if (inode.dev(), inode.ino()) != (target.dev(), target.ino()) {
        return Err(io::Error::other("known hosts file changed while opening"));
    }
    append_record(&mut file, &writer, line.as_bytes(), File::write)
}

/// Reserve blank lines with O_APPEND. Even a short reservation leaves only
/// delimiters, and an independent appender's bytes are never truncated.
/// Fill our own slot as a comment; activate only after the body is durable.
fn append_record(
    append: &mut File,
    writer: &File,
    line: &[u8],
    mut write: impl FnMut(&mut File, &[u8]) -> io::Result<usize>,
) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let body = line
        .strip_suffix(b"\n")
        .ok_or(io::ErrorKind::InvalidInput)?;
    let (first, rest) = body.split_first().ok_or(io::ErrorKind::InvalidInput)?;
    if body.contains(&b'\n') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let before = append.seek(SeekFrom::End(0))?;
    let mut last = [b'\n'];
    if before != 0 {
        append.read_exact_at(&mut last, before - 1)?;
    }
    let separator = usize::from(last != *b"\n");
    let length = line
        .len()
        .checked_add(separator)
        .ok_or(io::ErrorKind::InvalidInput)?;
    let mut remaining = length;
    let mut end = before;
    const BLANKS: &[u8] = &[b'\n'; 4096];
    while remaining > 0 {
        let chunk = BLANKS
            .get(..remaining.min(BLANKS.len()))
            .ok_or(io::ErrorKind::InvalidInput)?;
        let n = match write(append, chunk) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        end = end
            .checked_add(n as u64)
            .ok_or(io::ErrorKind::InvalidInput)?;
        if append.stream_position()? != end {
            return Err(io::Error::other("another writer appended to known hosts"));
        }
        remaining = remaining.checked_sub(n).ok_or(io::ErrorKind::InvalidData)?;
    }
    let start = before + separator as u64;
    writer.write_all_at(b"#", start)?;
    writer.write_all_at(rest, start + 1)?;
    writer.sync_data()?;
    writer.write_all_at(std::slice::from_ref(first), start)?;
    writer.sync_data()
}

/// Asks at most `HOST_KEY_TRIES` times: an askpass answering nonsense must not
/// spawn for ever, and the terminal is held to the same bound.
fn confirm_host_key(
    mut ask: impl FnMut() -> Result<String>,
    fingerprint: &str,
    logger: &Logger,
) -> Result<()> {
    for _ in 0..HOST_KEY_TRIES {
        let answer = ask().map_err(|error| {
            logger.error(&error.to_string());
            verification_failed()
        })?;
        match answer.as_str() {
            "no" | "No" | "NO" => return Err(verification_failed()),
            "yes" | "Yes" | "YES" => return Ok(()),
            other if other == fingerprint => return Ok(()),
            _ => logger.error("Please type 'yes', 'no' or the fingerprint."),
        }
    }
    Err(verification_failed())
}

trait PrivateDir {
    fn mode_private(&mut self) -> &mut Self;
}

impl PrivateDir for fs::DirBuilder {
    fn mode_private(&mut self) -> &mut Self {
        use std::os::unix::fs::DirBuilderExt;
        self.mode(0o700)
    }
}

fn verification_failed() -> Error {
    Error::refused("Host key verification failed.")
}

fn connect(
    host: &str,
    port: u16,
    ipv6: Option<bool>,
    timeout: Option<Duration>,
) -> Result<TcpStream> {
    let mut last = None;
    let addresses = (host, port).to_socket_addrs().map_err(|error| {
        Error::refused(format!("ssh: Could not resolve hostname {host}: {error}"))
    })?;
    for address in addresses.filter(|address| ipv6.is_none_or(|six| address.is_ipv6() == six)) {
        let attempt = match timeout {
            Some(limit) => TcpStream::connect_timeout(&address, limit),
            None => TcpStream::connect(address),
        };
        match attempt {
            Ok(stream) => return Ok(stream),
            Err(error) => last = Some(error),
        }
    }
    Err(Error::refused(format!(
        "ssh: connect to host {host} port {port}: {}",
        last.map_or_else(
            || "no address of the family asked for".to_string(),
            |error| error.to_string()
        )
    )))
}

/// `ServerAliveInterval` times its count: the time keepalive would give a peer.
fn keepalive_limit(options: &Options) -> Option<Duration> {
    let interval = options.server_alive_interval.filter(|value| *value > 0)?;
    let count = options
        .server_alive_count_max
        .unwrap_or(DEFAULT_ALIVE_COUNT)
        .max(1);
    Some(Duration::from_secs(
        interval.saturating_mul(u64::from(count)),
    ))
}

fn connect_limit(options: &Options) -> Option<Duration> {
    options
        .connect_timeout
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
}

/// How long a read may wait before the session is established, when no event
/// loop is there to send a keepalive. A local prompt does not read the socket,
/// so time spent at one does not count. `SetupClock` tightens this where
/// `ConnectTimeout` is set, up to the end of the first exchange.
fn setup_read_limit(options: &Options) -> Option<Duration> {
    connect_limit(options).or_else(|| keepalive_limit(options))
}

/// What one read may wait during authentication, which is past `ConnectTimeout`'s
/// deadline. Not the deadline's rest: a passphrase prompt can take a person longer.
fn auth_read_limit(options: &Options) -> Option<Duration> {
    keepalive_limit(options).or_else(|| connect_limit(options))
}

/// The same for an attempt to come back, on which the next one waits: never without
/// a limit, nor longer than its connecting may take.
fn auth_again_limit(options: &Options) -> Duration {
    let most = connect_limit(options).map_or(ATTEMPT_LIMIT, |limit| limit.max(ATTEMPT_LIMIT));
    auth_read_limit(options).map_or(most, |limit| limit.min(most))
}

/// Seconds `Reconnect` leaves a quiet line alone, and those its answer may take:
/// `ServerAliveInterval` and its count where they are set.
fn lifeline_seconds(options: &Options) -> (u32, u32) {
    match options.server_alive_interval.filter(|value| *value > 0) {
        None => (ASK_AFTER, PATIENCE),
        Some(interval) => {
            let interval = u32::try_from(interval).unwrap_or(u32::MAX);
            let count = options
                .server_alive_count_max
                .unwrap_or(DEFAULT_ALIVE_COUNT)
                .max(1);
            (interval, interval.saturating_mul(count))
        }
    }
}

/// A write stuck for as long as an answer may take is a dead line too.
fn lifeline_write_limit(options: &Options) -> Duration {
    let (_, patience) = lifeline_seconds(options);
    Duration::from_secs(u64::from(patience)).min(SESSION_WRITE_LIMIT)
}

/// Every session's bound on one write, and `ServerAliveInterval`'s if shorter.
fn session_write_limit(options: &Options) -> Duration {
    keepalive_limit(options).map_or(SESSION_WRITE_LIMIT, |limit| limit.min(SESSION_WRITE_LIMIT))
}

/// Applied to the one socket, which every clone of it shares. A write that
/// stalls blocks the only thread that would send a keepalive or notice a miss,
/// so the socket has to bound it.
fn apply_socket_limits(stream: &TcpStream, options: &Options) -> Result<()> {
    stream.set_read_timeout(setup_read_limit(options))?;
    stream.set_write_timeout(Some(session_write_limit(options)))?;
    Ok(())
}

/// `ConnectTimeout` over the identification and the first exchange, as one
/// absolute deadline. A limit on one read is no limit on a server sending a byte
/// at a time. Shared with the host-key question, whose time does not count.
#[derive(Clone, Default)]
struct SetupClock(Arc<Mutex<Option<Instant>>>);

impl SetupClock {
    fn until(limit: Option<Duration>) -> Self {
        Self(Arc::new(Mutex::new(
            limit.map(|limit| Instant::now() + limit),
        )))
    }

    fn deadline(&self) -> Option<Instant> {
        self.0.lock().ok().and_then(|deadline| *deadline)
    }

    fn extend(&self, by: Duration) {
        if let Ok(mut deadline) = self.0.lock() {
            *deadline = deadline.map(|at| at + by);
        }
    }

    fn stop(&self) {
        if let Ok(mut deadline) = self.0.lock() {
            *deadline = None;
        }
    }
}

/// The socket as the setup reads it: the deadline re-armed before every read, so
/// `read_exact`'s loop cannot multiply it, in the manner of `ipc::UntilDeadline`.
struct SetupStream {
    stream: TcpStream,
    clock: SetupClock,
}

impl Read for SetupStream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if let Some(deadline) = self.clock.deadline() {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero())
                .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))?;
            self.stream.set_read_timeout(Some(remaining))?;
        }
        self.stream.read(out)
    }
}

impl Write for SetupStream {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.stream.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn is_timeout(error: &Error) -> bool {
    matches!(
        error,
        Error::Io(error) if matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        )
    )
}

/// td-remote matches this text at the default `LogLevel`.
fn timeout_message(destination: &str) -> String {
    format!("Timeout, server {destination} not responding.")
}

/// The blocking link before the session starts. A server may start a rekey at
/// any point here, however long a passphrase prompt kept this thread from
/// reading, so messages arrive through `next_message`, which runs one to its end.
struct AuthLink<'a, R, W, E> {
    reader: &'a mut PacketReader<R>,
    writer: &'a mut PacketWriter<W>,
    kex: &'a mut Kex,
    env: &'a mut E,
}

impl<R: Read, W: Write, E: KexEnvironment> AuthLink<'_, R, W, E> {
    /// Our KEXINIT only ever answers the peer's and `next_message` then stays
    /// until that exchange ends, so nothing is ever sent mid-exchange.
    fn send(&mut self, payload: &[u8]) -> Result<()> {
        self.writer.write_packet(payload)
    }

    /// The next message for the caller, after what the transport itself owns.
    fn next_message(&mut self) -> Result<Vec<u8>> {
        loop {
            let payload = self.reader.read_packet()?;
            let number = payload.first().copied().unwrap_or(0);
            match number {
                msg::DISCONNECT => return Err(conn::disconnected(&payload)),
                number if msg::is_kex(number) => {
                    conn::kex_step(self.reader, self.writer, self.kex, self.env, &payload)?;
                }
                number if self.kex.peer_committed() && !msg::is_generic_transport(number) => {
                    return Err(Error::protocol(format!(
                        "message {number} after the peer's KEXINIT"
                    )));
                }
                msg::IGNORE | msg::DEBUG | msg::EXT_INFO | msg::UNIMPLEMENTED => {}
                msg::GLOBAL_REQUEST => {
                    let mut request = Reader::new(payload.get(1..).unwrap_or_default());
                    let _name = request.string()?;
                    if request.bool()? {
                        self.send(&[msg::REQUEST_FAILURE])?;
                    }
                }
                _ => return Ok(payload),
            }
        }
    }
}

fn userauth_service<R: Read, W: Write, E: KexEnvironment>(
    link: &mut AuthLink<'_, R, W, E>,
) -> Result<()> {
    let mut request = Writer::message(msg::SERVICE_REQUEST);
    request.str("ssh-userauth");
    link.send(request.as_slice())?;
    let payload = link.next_message()?;
    match payload.first().copied() {
        Some(msg::SERVICE_ACCEPT) => Ok(()),
        other => Err(Error::protocol(format!(
            "unexpected message {other:?} awaiting the auth service"
        ))),
    }
}

struct Identity<'a> {
    path: &'a Path,
    file: PrivateKeyFile,
}

/// What OpenSSH refuses, and a key someone else owns: anyone else could have
/// replaced it, or read it.
fn identity_problem(uid: u32, mode: u32, caller: u32, path: &Path) -> Option<String> {
    if uid != caller {
        return Some(format!(
            "Bad owner on '{}': it is not yours.\nThis private key will be ignored.",
            path.display()
        ));
    }
    let mode = mode & 0o777;
    if mode & 0o077 != 0 {
        return Some(format!(
            "Permissions 0{mode:o} for '{}' are too open.\nThis private key will be ignored.",
            path.display()
        ));
    }
    None
}

fn load_identity<'a>(
    admission: &td_alloc::Alloc,
    path: &'a Path,
    logger: &Logger,
) -> Result<Option<Identity<'a>>> {
    // Opened first, so what is judged is what is read.
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) => {
            logger.debug(&format!("identity file {} : {error}", path.display()));
            return Ok(None);
        }
    };
    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(error) => {
            logger.debug(&format!("identity file {} : {error}", path.display()));
            return Ok(None);
        }
    };
    let caller = match caller_uid() {
        Ok(caller) => caller,
        Err(error) => {
            logger.error(&format!("{}: {error}", path.display()));
            return Ok(None);
        }
    };
    if let Some(problem) = identity_problem(metadata.uid(), metadata.mode(), caller, path) {
        logger.error(&problem);
        return Ok(None);
    }
    if metadata.len() as usize > crate::keyfile::MAX_PRIVATE_KEY_FILE {
        logger.error(&format!("{} is too large to be a key", path.display()));
        return Ok(None);
    }
    match PrivateKeyFile::read_file(admission, &mut file) {
        Ok(file) => Ok(Some(Identity { path, file })),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::OutOfMemory => Err(Error::Io(e)),
        Err(error) => {
            logger.debug(&format!("skipping {}: {error}", path.display()));
            Ok(None)
        }
    }
}

fn decrypt_identity(
    admission: &td_alloc::Alloc,
    identity: &Identity<'_>,
    attempts: u32,
    mut ask: impl FnMut(&str) -> Result<Vec<u8>>,
) -> Result<PrivateKey> {
    if !identity.file.is_encrypted() {
        return identity.file.decrypt(admission, None);
    }
    let prompt = td_alloc::format_in(
        admission,
        format_args!("Enter passphrase for key '{}': ", identity.path.display()),
    )
    .map_err(|_| td_alloc::Error)?;
    let mut remaining = attempts.max(1);
    loop {
        let mut answer = ask(&prompt)?;
        if answer.is_empty() {
            return Err(Error::refused("no passphrase given"));
        }
        let result = identity.file.decrypt(admission, Some(&answer));
        td_primitives::ct::zero(&mut answer);
        match result {
            Ok(key) => return Ok(key),
            Err(Error::Refused(_)) if remaining > 1 => remaining -= 1,
            Err(error) => return Err(error),
        }
    }
}

fn auth_request(user: &str, method: &str) -> Writer {
    let mut request = Writer::message(msg::USERAUTH_REQUEST);
    request.str(user).str("ssh-connection").str(method);
    request
}

/// RFC 4252 section 7's signed data, which server and client must build alike.
pub fn signed_auth_data_in(
    admission: &impl td_alloc::Reservations,
    session_id: &[u8],
    user: &str,
    algorithm: &str,
    blob: &[u8],
) -> Result<Vec<u8>> {
    let capacity = [session_id.len(), user.len(), algorithm.len(), blob.len()]
        .into_iter()
        .fold(
            6 * 4 + 2 + "ssh-connection".len() + "publickey".len(),
            usize::saturating_add,
        );
    let mut data = Writer::reserved_in(admission, capacity)?;
    data.string(session_id);
    data.u8(msg::USERAUTH_REQUEST);
    data.str(user).str("ssh-connection").str("publickey");
    data.bool(true);
    data.str(algorithm);
    data.string(blob);
    Ok(data.into_vec())
}

/// Who to log in as, and with what.
struct Login<'a> {
    user: &'a str,
    identities: &'a [Identity<'a>],
    prompts: u32,
    batch: bool,
    logger: &'a Logger,
    /// Who has the terminal, when that is not this thread.
    terminal: Option<&'a Sender<News<Line>>>,
}

impl Login<'_> {
    fn secret(&self, prompt: &str) -> Result<Vec<u8>> {
        let prompter = Prompter::new(self.batch);
        match self.terminal {
            Some(terminal) if !self.batch => asking(terminal, || prompter.secret(prompt)),
            _ => prompter.secret(prompt),
        }
    }
}

fn authenticate<R: Read, W: Write, E: KexEnvironment>(
    admission: &td_alloc::Alloc,
    link: &mut AuthLink<'_, R, W, E>,
    session_id: &[u8],
    login: &Login<'_>,
) -> Result<()> {
    let (user, logger) = (login.user, login.logger);
    link.send(auth_request(user, "none").as_slice())?;
    if await_auth_reply(link, logger)? == AuthReply::Success {
        return Ok(());
    }
    for identity in login.identities {
        let public = identity.file.public();
        let blob = public.blob_in(admission)?;
        let algorithm = public.algorithm();
        let key_type = crate::signature::name(algorithm);
        logger.debug(&format!(
            "Offering public key: {} {key_type} {}",
            identity.path.display(),
            fingerprint_of_blob(&blob)
        ));
        let mut query = auth_request(user, "publickey");
        query.bool(false).str(algorithm).string(&blob);
        link.send(query.as_slice())?;
        match await_auth_reply(link, logger)? {
            AuthReply::Failure => continue,
            AuthReply::Success => return Ok(()),
            AuthReply::KeyOk => {}
        }
        let ask = |prompt: &str| login.secret(prompt);
        let key = match decrypt_identity(admission, identity, login.prompts, ask) {
            Ok(key) => key,
            Err(Error::Aborted) => return Err(Error::Aborted),
            Err(Error::Io(e)) if e.kind() == io::ErrorKind::OutOfMemory => {
                return Err(Error::Io(e))
            }
            Err(error) => {
                logger.error(&format!(
                    "Load key \"{}\": {error}",
                    identity.path.display()
                ));
                continue;
            }
        };
        let payload = signed_auth_data_in(admission, session_id, user, algorithm, &blob)?;
        let signature = key.sign_blob_in(admission, &payload)?;
        let mut request = auth_request(user, "publickey");
        request
            .bool(true)
            .str(algorithm)
            .string(&blob)
            .string(&signature);
        link.send(request.as_slice())?;
        match await_auth_reply(link, logger)? {
            AuthReply::Success => return Ok(()),
            AuthReply::Failure | AuthReply::KeyOk => {}
        }
    }
    Err(Error::refused("Permission denied (publickey)."))
}

#[derive(Debug, PartialEq, Eq)]
enum AuthReply {
    Success,
    Failure,
    KeyOk,
}

fn await_auth_reply<R: Read, W: Write, E: KexEnvironment>(
    link: &mut AuthLink<'_, R, W, E>,
    logger: &Logger,
) -> Result<AuthReply> {
    loop {
        let payload = link.next_message()?;
        match payload.first().copied() {
            Some(msg::USERAUTH_SUCCESS) => return Ok(AuthReply::Success),
            Some(msg::USERAUTH_FAILURE) => return Ok(AuthReply::Failure),
            Some(msg::USERAUTH_PK_OK) => return Ok(AuthReply::KeyOk),
            Some(msg::USERAUTH_BANNER) => {
                let mut banner = Reader::new(payload.get(1..).unwrap_or_default());
                let text = String::from_utf8_lossy(banner.string()?).into_owned();
                // The logger is what keeps a server's escapes off the terminal.
                logger.info(text.trim_end_matches(['\r', '\n']));
            }
            other => {
                return Err(Error::protocol(format!(
                    "unexpected message {other:?} during authentication"
                )))
            }
        }
    }
}

/// Restores the terminal on every exit path that runs destructors, and the
/// explicit `exit` paths call `restore` first. It is stdin's terminal: the one
/// that was tested and the one whose keys become channel data.
struct TerminalGuard {
    saved: sys::Termios,
    active: bool,
}

impl TerminalGuard {
    /// `polled` for a terminal that a lost connection has to give up.
    fn enter(polled: bool) -> Option<Self> {
        let saved = sys::terminal_attributes(io::stdin()).ok()?;
        let raw = if polled {
            saved.raw_polled()
        } else {
            saved.raw()
        };
        sys::set_terminal_attributes(io::stdin(), &raw).ok()?;
        set_terminal_raw(true);
        Some(Self {
            saved,
            active: true,
        })
    }

    fn restore(&mut self) {
        if self.active {
            let _ = sys::set_terminal_attributes(io::stdin(), &self.saved);
            set_terminal_raw(false);
            self.active = false;
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// The escape character then `.`, after a newline, disconnects; it twice sends
/// itself. Nothing else escapes.
pub(crate) struct EscapeFilter {
    escape: u8,
    at_line_start: bool,
    pending: bool,
}

impl EscapeFilter {
    pub(crate) fn new(escape: u8) -> Self {
        Self {
            escape,
            at_line_start: true,
            pending: false,
        }
    }

    /// Appends what is not the escape's to `output`. True when it asks to disconnect.
    fn filter(&mut self, input: &[u8], output: &mut Vec<u8>) -> bool {
        self.pass(input, |byte| output.push(byte))
    }

    /// `filter`, with each byte that goes on given to `out`.
    pub(crate) fn pass(&mut self, input: &[u8], mut out: impl FnMut(u8)) -> bool {
        for byte in input {
            if self.pending {
                self.pending = false;
                if *byte == b'.' {
                    return true;
                }
                out(self.escape);
                if *byte == self.escape {
                    self.at_line_start = false;
                    continue;
                }
            } else if self.at_line_start && *byte == self.escape {
                self.pending = true;
                continue;
            }
            out(*byte);
            self.at_line_start = matches!(byte, b'\r' | b'\n');
        }
        false
    }
}

/// What `~.` needs to end a session that nothing else can.
struct EscapeExit {
    events: conn::EventSender,
    escaped: Arc<AtomicBool>,
    /// The socket, to end a write the core is blocked in, which no event can reach.
    control: TcpStream,
    /// The terminal as it was, for a core that nothing can free.
    cooked: sys::Termios,
}

impl EscapeExit {
    /// The core says goodbye if it is listening. If it is stuck in a write to a
    /// server that stopped reading, ending the socket is the one thing that frees
    /// it, and is what `~.` is for. The queue may be full for the same reason. A
    /// core still here after that is printing to a stderr nobody reads, where no
    /// socket reaches it, so this thread ends the process as the core would have.
    fn disconnect(&self) {
        self.escaped.store(true, Ordering::SeqCst);
        let _ = self.events.try_send(Event::EscapeDisconnect);
        thread::sleep(FAREWELL_WRITE);
        let _ = self.control.shutdown(Shutdown::Both);
        thread::sleep(ESCAPE_LAST_RESORT);
        let _ = sys::set_terminal_attributes(io::stdin(), &self.cooked);
        set_terminal_raw(false);
        std::process::exit(EXIT_FAILURE);
    }
}

/// A raw terminal's stdin, read apart from the source that sends it. The source
/// waits for window and for a rekey's end, which a server can make for ever, and
/// `~.` has to be read all the same. So it is, until `ESCAPE_BACKLOG` chunks are
/// waiting for a window that does not open, as OpenSSH also stops reading.
///
/// What the window has room for now, while the source holds nothing of its own,
/// goes from the reading thread straight to the core: a keystroke then wakes one
/// thread fewer, which on a busy machine is one wait for a CPU fewer. It goes only
/// if the core's queue has room now, so the reading thread waits on nothing but
/// the backlog, and `~.` is read behind a core blocked in a write.
struct EscapingStdin {
    chunks: Receiver<Vec<u8>>,
    pending: Vec<u8>,
    order: Arc<SourceOrder>,
}

/// What lets a chunk pass the source and stay in order: none queued for it, and
/// the source waiting for the next, so all it was given has been sent.
#[derive(Default)]
struct SourceOrder {
    queued: AtomicUsize,
    idle: AtomicBool,
}

/// The way past the source, and what it may carry.
struct Direct {
    credit: Arc<Credit>,
    max_packet: usize,
}

impl Direct {
    /// Sends `data` to the core now if that keeps its order and waits for
    /// nothing; otherwise the data back, with any credit taken for it returned.
    fn pass(
        &self,
        data: Vec<u8>,
        order: &SourceOrder,
        events: &conn::EventSender,
    ) -> Option<Vec<u8>> {
        let len = data.len();
        // Only the reading thread queues, so with none queued and the source idle
        // nothing it was given is still to be sent.
        if order.queued.load(Ordering::SeqCst) != 0
            || !order.idle.load(Ordering::SeqCst)
            || len > conn::source_chunk(self.max_packet)
            || !self.credit.take_now(len)
        {
            return Some(data);
        }
        let data = events.send_output_now(SESSION_CHANNEL, false, data).err()?;
        self.credit.add(u32::try_from(len).unwrap_or(u32::MAX));
        Some(data)
    }
}

impl EscapingStdin {
    fn spawn<R: Read + Send + 'static>(
        mut input: R,
        mut filter: EscapeFilter,
        exit: EscapeExit,
        direct: Direct,
    ) -> Self {
        let (sender, chunks) = mpsc::sync_channel(ESCAPE_BACKLOG);
        let starter = exit.events.clone();
        let order = Arc::new(SourceOrder::default());
        let ours = order.clone();
        conn::start_thread(&starter, move || {
            let mut raw = [0u8; 4096];
            loop {
                let got = match input.read(&mut raw) {
                    Ok(0) => return,
                    Ok(got) => got,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => return,
                };
                let mut out = Vec::with_capacity(got + 1);
                if filter.filter(raw.get(..got).unwrap_or_default(), &mut out) {
                    exit.disconnect();
                    return;
                }
                if out.is_empty() {
                    continue;
                }
                let Some(out) = direct.pass(out, &ours, &exit.events) else {
                    continue;
                };
                ours.queued.fetch_add(1, Ordering::SeqCst);
                if sender.send(out).is_err() {
                    return;
                }
            }
        });
        Self {
            chunks,
            pending: Vec::new(),
            order,
        }
    }
}

impl Read for EscapingStdin {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            if !self.pending.is_empty() {
                let count = buffer.len().min(self.pending.len());
                let (head, _) = buffer.split_at_mut(count);
                head.copy_from_slice(self.pending.get(..count).unwrap_or_default());
                self.pending.drain(..count);
                return Ok(count);
            }
            self.order.idle.store(true, Ordering::SeqCst);
            let received = self.chunks.recv();
            // Busy before the count drops, so a chunk read meanwhile queues.
            self.order.idle.store(false, Ordering::SeqCst);
            let Ok(chunk) = received else {
                return Ok(0);
            };
            self.order.queued.fetch_sub(1, Ordering::SeqCst);
            self.pending = chunk;
        }
    }
}

/// Everything after the transport: one session channel and the event loop.
/// Begins stdin once the channel is open and the terminal is settled: maximum
/// packet, its credit, and, if stdin's terminal went raw, what it was before.
type StdinStarter = Box<dyn FnOnce(usize, Arc<Credit>, Option<sys::Termios>) + Send>;

/// A request the server still owes an answer, in the order it answers them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    Pty,
    Session,
}

struct Session {
    peer_channel: Option<u32>,
    credit: Option<Arc<Credit>>,
    window: LocalWindow,
    stdout: Option<Sink>,
    stderr: Option<Sink>,
    handles: Vec<JoinHandle<()>>,
    exit_code: Option<i32>,
    want_tty: bool,
    /// Stdin is a terminal, to go raw once a PTY is granted and only then.
    stdin_is_tty: bool,
    /// Raw already where a lost connection left it so.
    guard: Option<TerminalGuard>,
    /// With `Reconnect`: what the far side has done to the terminal.
    modes: Option<Modes>,
    max_packet: u32,
    start_stdin: Option<StdinStarter>,
    /// `-n`: stdin is never read, so nothing else signals EOF.
    stdin_null: bool,
    command: Option<Vec<u8>>,
    env: Vec<(String, Vec<u8>)>,
    term: String,
    size: sys::Winsize,
    pending: VecDeque<Pending>,
    /// Stdout's consumer has gone, and the server has been told.
    stdout_broken: bool,
    logger: Logger,
}

/// Hands data to its sink, whose write will credit the window. False when there
/// is no such write coming, and the caller has to credit it.
fn forward(sink: Option<&Sink>, data: &[u8]) -> bool {
    sink.is_some_and(|sink| sink.send(data))
}

impl Session {
    fn open_message() -> Vec<u8> {
        let mut open = Writer::message(msg::CHANNEL_OPEN);
        open.str("session")
            .u32(SESSION_CHANNEL)
            .u32(CHANNEL_WINDOW)
            .u32(CHANNEL_MAX_PACKET);
        open.into_vec()
    }

    fn on_confirmation<W: Write, E: KexEnvironment>(
        &mut self,
        reader: &mut Reader<'_>,
        conn: &mut Conn<W, E>,
    ) -> Result<()> {
        let local = reader.u32()?;
        if local != SESSION_CHANNEL || self.peer_channel.is_some() {
            return Err(Error::protocol("unexpected channel confirmation"));
        }
        let peer = reader.u32()?;
        let window = reader.u32()?;
        let max_packet = reader.u32()?;
        self.peer_channel = Some(peer);
        self.max_packet = max_packet.min(CHANNEL_MAX_PACKET);
        let credit = conn.new_credit(window);
        self.credit = Some(credit.clone());
        for (name, value) in &self.env {
            let mut request = channel_request(peer, "env", false);
            request.str(name).string(value);
            conn.send(request.into_vec())?;
        }
        if self.want_tty {
            let mut request = channel_request(peer, "pty-req", true);
            request
                .str(&self.term)
                .u32(u32::from(self.size.columns))
                .u32(u32::from(self.size.rows))
                .u32(u32::from(self.size.width))
                .u32(u32::from(self.size.height));
            // Only TTY_OP_END: the server gives a new terminal its own defaults.
            request.string(&[0]);
            self.pending.push_back(Pending::Pty);
            conn.send(request.into_vec())?;
        }
        let request = match &self.command {
            Some(command) => {
                let mut request = channel_request(peer, "exec", true);
                request.string(command);
                request
            }
            None => channel_request(peer, "shell", true),
        };
        self.pending.push_back(Pending::Session);
        conn.send(request.into_vec())?;
        if self.stdin_null {
            let mut eof = Writer::message(msg::CHANNEL_EOF);
            eof.u32(peer);
            conn.send(eof.into_vec())?;
        }
        // A terminal is only settled by the answer to its request.
        if !self.want_tty {
            self.begin_stdin(None);
        }
        Ok(())
    }

    fn begin_stdin(&mut self, cooked: Option<sys::Termios>) {
        if let (Some(start), Some(credit)) = (self.start_stdin.take(), self.credit.clone()) {
            start(self.max_packet as usize, credit, cooked);
        }
    }

    /// The terminal goes raw only for a PTY that exists: a refused one leaves it
    /// cooked, and the session usable, as OpenSSH says it does.
    fn on_pty_reply(&mut self, granted: bool) {
        if granted {
            match &self.guard {
                Some(guard) => discard_typed(&guard.saved),
                None if self.stdin_is_tty => {
                    self.guard = TerminalGuard::enter(self.modes.is_some());
                }
                None => {}
            }
        } else {
            self.guard = None;
            self.logger.error(&format!(
                "PTY allocation request failed on channel {SESSION_CHANNEL}"
            ));
        }
        self.begin_stdin(self.guard.as_ref().map(|guard| guard.saved));
    }

    /// `eow@openssh.com`, as OpenSSH sends it, for the program writing to a
    /// consumer that has gone. What is still coming is discarded and credited: the
    /// window is shared with stderr, and a server may finish what it was sending.
    fn on_stdout_broken<W: Write, E: KexEnvironment>(
        &mut self,
        conn: &mut Conn<W, E>,
    ) -> Result<()> {
        self.stdout_broken = true;
        if let Some(peer) = self.peer_channel {
            conn.send(channel_request(peer, "eow@openssh.com", false).into_vec())?;
        }
        Ok(())
    }

    fn on_exit_report(&mut self, report: ExitReport) {
        self.exit_code = Some(match report {
            ExitReport::Status(status) => status,
            ExitReport::Signal(signal) => {
                // What this client's own eow asked for is no news to anyone.
                if !(self.stdout_broken && signal == "PIPE") {
                    self.logger
                        .info(&format!("Remote command exited on signal {signal}"));
                }
                EXIT_FAILURE
            }
        });
    }

    /// Reopens the window as far as `bytes` allow.
    fn grant_window<W: Write, E: KexEnvironment>(
        &mut self,
        bytes: usize,
        conn: &mut Conn<W, E>,
    ) -> Result<()> {
        let bytes = u32::try_from(bytes).unwrap_or(u32::MAX);
        if let (Some(grant), Some(peer)) = (self.window.consumed(bytes), self.peer_channel) {
            let mut message = Writer::message(msg::CHANNEL_WINDOW_ADJUST);
            message.u32(peer).u32(grant);
            conn.send(message.into_vec())?;
        }
        Ok(())
    }

    /// Handles one connection-layer message. True when the session has ended.
    fn on_message<W: Write, E: KexEnvironment>(
        &mut self,
        payload: &[u8],
        seq: u32,
        conn: &mut Conn<W, E>,
    ) -> Result<bool> {
        let number = payload.first().copied().unwrap_or(0);
        let mut reader = Reader::new(payload.get(1..).unwrap_or_default());
        match number {
            msg::GLOBAL_REQUEST => {
                let _name = reader.string()?;
                if reader.bool()? {
                    conn.send(vec![msg::REQUEST_FAILURE])?;
                }
            }
            msg::REQUEST_SUCCESS | msg::REQUEST_FAILURE => {}
            msg::CHANNEL_OPEN_CONFIRMATION => self.on_confirmation(&mut reader, conn)?,
            msg::CHANNEL_OPEN_FAILURE => {
                let _ = reader.u32()?;
                let _ = reader.u32()?;
                let text = peer_text(reader.string()?);
                return Err(Error::refused(format!("channel open failed: {text}")));
            }
            msg::CHANNEL_OPEN => {
                let _ = reader.string()?;
                let peer = reader.u32()?;
                let mut failure = Writer::message(msg::CHANNEL_OPEN_FAILURE);
                failure
                    .u32(peer)
                    .u32(msg::OPEN_ADMINISTRATIVELY_PROHIBITED)
                    .str("td-ssh opens no channels for the server")
                    .str("");
                conn.send(failure.into_vec())?;
            }
            msg::CHANNEL_WINDOW_ADJUST => {
                let _ = reader.u32()?;
                let grant = reader.u32()?;
                if let Some(credit) = &self.credit {
                    credit.add(grant);
                }
            }
            msg::CHANNEL_DATA => {
                let _ = reader.u32()?;
                let data = reader.string()?;
                self.window.charge(data.len())?;
                if let Some(modes) = &mut self.modes {
                    modes.read(data);
                }
                if !forward(self.stdout.as_ref(), data) {
                    self.grant_window(data.len(), conn)?;
                }
            }
            msg::CHANNEL_EXTENDED_DATA => {
                let _ = reader.u32()?;
                let kind = reader.u32()?;
                let data = reader.string()?;
                self.window.charge(data.len())?;
                let sink = self
                    .stderr
                    .as_ref()
                    .filter(|_| kind == msg::EXTENDED_DATA_STDERR);
                if !forward(sink, data) {
                    self.grant_window(data.len(), conn)?;
                }
            }
            msg::CHANNEL_EOF => {
                self.stdout = None;
                self.stderr = None;
            }
            msg::CHANNEL_REQUEST => {
                let _ = reader.u32()?;
                let request = reader.str()?;
                let want_reply = reader.bool()?;
                if let Some(report) = ExitReport::read(request, &mut reader)? {
                    self.on_exit_report(report);
                }
                if want_reply {
                    if let Some(peer) = self.peer_channel {
                        let mut reply = Writer::message(msg::CHANNEL_FAILURE);
                        reply.u32(peer);
                        conn.send(reply.into_vec())?;
                    }
                }
            }
            msg::CHANNEL_SUCCESS => {
                if self.pending.pop_front() == Some(Pending::Pty) {
                    self.on_pty_reply(true);
                }
            }
            msg::CHANNEL_FAILURE => match self.pending.pop_front() {
                Some(Pending::Pty) => self.on_pty_reply(false),
                Some(Pending::Session) => {
                    return Err(Error::refused("the server refused the session request"));
                }
                None => {}
            },
            msg::CHANNEL_CLOSE => {
                // The server has ended the session, so a reply it cannot take, as when
                // its end of connection came straight after, changes nothing.
                if let Some(peer) = self.peer_channel {
                    let mut close = Writer::message(msg::CHANNEL_CLOSE);
                    close.u32(peer);
                    let _ = conn.send(close.into_vec());
                }
                return Ok(true);
            }
            _ => {
                let mut reply = Writer::message(msg::UNIMPLEMENTED);
                reply.u32(seq);
                conn.send(reply.into_vec())?;
            }
        }
        Ok(false)
    }
}

/// How a command ended, as the server said in a channel request.
enum ExitReport {
    Status(i32),
    Signal(String),
}

impl ExitReport {
    /// `reader` is past the request's name and `want_reply`.
    fn read(request: &str, reader: &mut Reader<'_>) -> Result<Option<Self>> {
        Ok(match request {
            "exit-status" => Some(Self::Status(
                i32::try_from(reader.u32()? & 0xff).unwrap_or(EXIT_FAILURE),
            )),
            "exit-signal" => Some(Self::Signal(peer_text(reader.string()?))),
            _ => None,
        })
    }

    /// What a message the core never got to says, if it says this.
    fn in_packet(payload: &[u8]) -> Option<Self> {
        let (&number, rest) = payload.split_first()?;
        if number != msg::CHANNEL_REQUEST {
            return None;
        }
        let mut reader = Reader::new(rest);
        reader.u32().ok()?;
        let request = reader.str().ok()?;
        reader.bool().ok()?;
        Self::read(request, &mut reader).ok()?
    }
}

/// How long `~.` lets the output land, from whenever it comes.
struct EscapeWait<'a> {
    escaped: &'a AtomicBool,
    patience: Duration,
}

/// Puts the terminal back, then waits for the output already received to land.
/// The terminal comes first because a stalled consumer can hold that wait open for
/// as long as it likes, unless `~.` is pressed, which it then outlasts by only
/// `patience`. A core stuck elsewhere is `EscapeExit::disconnect`'s to end.
fn finish_output(
    restore: impl FnOnce(),
    handles: Vec<JoinHandle<()>>,
    receiver: &EventReceiver,
    escape: &EscapeWait<'_>,
    observe: &mut impl FnMut(Event),
) {
    restore();
    drain_while_joining(handles, receiver, escape, observe);
}

/// A sink sends an event per packet it writes and this is the only thread
/// draining them, so a plain join would deadlock on a full queue, and dropping
/// the receiver would make the sinks return with output unwritten. Only the sinks
/// ending ends this: a peer still sending would keep the queue itself alive for
/// ever. So the look at what they left behind is bounded too. `observe` sees every
/// event taken.
fn drain_while_joining(
    handles: Vec<JoinHandle<()>>,
    receiver: &EventReceiver,
    escape: &EscapeWait<'_>,
    observe: &mut impl FnMut(Event),
) {
    let mut give_up = None;
    for handle in handles {
        while !handle.is_finished() {
            if escape.escaped.load(Ordering::SeqCst) {
                let at = *give_up.get_or_insert_with(|| Instant::now() + escape.patience);
                if Instant::now() >= at {
                    return;
                }
            }
            match receiver.recv_timeout(DRAIN_POLL) {
                Ok(event) => observe(event),
                Err(RecvTimeoutError::Disconnected) => thread::sleep(DRAIN_POLL),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        let _ = handle.join();
    }
    for _ in 0..conn::EVENT_QUEUE {
        match receiver.recv_timeout(Duration::ZERO) {
            Ok(event) => observe(event),
            Err(_) => return,
        }
    }
}

fn channel_request(peer: u32, name: &str, want_reply: bool) -> Writer {
    let mut request = Writer::message(msg::CHANNEL_REQUEST);
    request.u32(peer).str(name).bool(want_reply);
    request
}

/// The name and home `/etc/passwd` gives a uid.
fn passwd_entry(table: &str, uid: u32) -> Option<(String, String)> {
    table.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next().filter(|name| !name.is_empty())?;
        let listed: u32 = fields.nth(1)?.parse().ok()?;
        let home = fields.nth(2)?;
        (listed == uid).then(|| (name.to_string(), home.to_string()))
    })
}

/// The real uid's entry. What is unavailable is only a problem if it is needed.
fn caller_passwd_entry() -> Option<(String, String)> {
    let table = fs::read_to_string("/etc/passwd").ok()?;
    passwd_entry(&table, caller_uid().ok()?)
}

/// The user's home directory and name, from the environment first and otherwise
/// the real uid's entry: td-agent's environment holds neither. No name at all is
/// an error once one is needed, not a login attempt as somebody called `unknown`.
fn local_identity(
    variable: impl Fn(&str) -> Option<OsString>,
    entry: impl FnOnce() -> Option<(String, String)>,
) -> (PathBuf, Option<String>) {
    let set = |name: &str| variable(name).filter(|value| !value.is_empty());
    let home = set("HOME");
    let user = set("USER")
        .or_else(|| set("LOGNAME"))
        .and_then(|user| user.into_string().ok());
    if let (Some(home), Some(user)) = (&home, &user) {
        return (PathBuf::from(home), Some(user.clone()));
    }
    let (entry_user, entry_home) = entry().unzip();
    let home = home
        .or(entry_home
            .filter(|home| !home.is_empty())
            .map(OsString::from))
        .map_or_else(|| PathBuf::from("/"), PathBuf::from);
    (home, user.or(entry_user))
}

/// `-F FILE` alone, `-F none` for nothing at all, else the user's then the
/// system's file.
fn read_configuration(
    admission: &td_alloc::Alloc,
    options: &mut Options,
    config_file: Option<&Path>,
    host: &str,
    home: &Path,
) -> Result<()> {
    match config_file {
        Some(path) if path.as_os_str() == "none" => Ok(()),
        Some(path) => options.read_file(admission, path, host, Origin::Given),
        None => {
            let user_config = home.join(".ssh/config");
            if user_config.exists() {
                options.read_file(admission, &user_config, host, Origin::User)?;
            }
            let system = Path::new("/etc/ssh/ssh_config");
            if system.exists() {
                options.read_file(admission, system, host, Origin::Given)?;
            }
            Ok(())
        }
    }
}

/// The files a `UserKnownHostsFile` or `GlobalKnownHostsFile` names. `none` is
/// no file, so nothing is read or recorded, not a file called `none`.
fn known_hosts_files(
    admission: &td_alloc::Alloc,
    configured: Option<&Vec<String>>,
    defaults: &[&str],
    expand: impl Fn(&str) -> Result<PathBuf>,
) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    match configured {
        Some(files) => {
            let files = || files.iter().filter(|f| !f.eq_ignore_ascii_case("none"));
            td_alloc::reserve_vec_exact(admission, &mut paths, files().count())?;
            for file in files() {
                td_alloc::push_in(admission, &mut paths, expand(file)?)?;
            }
        }
        None => {
            td_alloc::reserve_vec_exact(admission, &mut paths, defaults.len())?;
            for path in defaults {
                td_alloc::push_in(admission, &mut paths, expand(path)?)?;
            }
        }
    }
    Ok(paths)
}

fn identity_paths(
    admission: &td_alloc::Alloc,
    identity_args: &[String],
    options: &Options,
    expand: impl Fn(&str) -> Result<PathBuf>,
) -> Result<Vec<PathBuf>> {
    let mut identity_paths: Vec<PathBuf> = Vec::new();
    let configured = || {
        identity_args
            .iter()
            .chain(&options.identity_files)
            .filter(|value| !value.eq_ignore_ascii_case("none"))
    };
    td_alloc::reserve_vec_exact(admission, &mut identity_paths, configured().count())?;
    for value in configured() {
        td_alloc::push_in(admission, &mut identity_paths, expand(value)?)?;
    }
    let explicit_identities = !identity_paths.is_empty()
        || options
            .identity_files
            .iter()
            .any(|value| value.eq_ignore_ascii_case("none"));
    if !explicit_identities {
        let enabled = options
            .pubkey_algorithms
            .as_deref()
            .unwrap_or(crate::signature::ALGORITHMS);
        td_alloc::reserve_vec_exact(admission, &mut identity_paths, enabled.len())?;
        for &algorithm in enabled {
            let path = match algorithm {
                crate::signature::HYBRID => "~/.ssh/id_mldsa87_p384",
                crate::signature::ED448 => "~/.ssh/id_mldsa87_ed448",
                _ => "~/.ssh/id_ed25519",
            };
            td_alloc::push_in(admission, &mut identity_paths, expand(path)?)?;
        }
    }
    Ok(identity_paths)
}

/// A connection through authentication, ready for the session stage.
struct Established<'a> {
    reader: PacketReader<SetupStream>,
    writer: PacketWriter<TcpStream>,
    kex: Kex,
    env: ClientEnv<'a>,
}

/// A server that has said it speaks SSH.
struct Greeted {
    stream: SetupStream,
    write_half: TcpStream,
    version: String,
}

impl Greeted {
    fn by(stream: TcpStream, clock: SetupClock) -> Result<Self> {
        let write_half = stream.try_clone()?;
        let mut stream = SetupStream { stream, clock };
        let version = exchange_versions(&mut stream, true)?;
        Ok(Self {
            stream,
            write_half,
            version,
        })
    }
}

fn log_in<'a>(
    server: Greeted,
    mut env: ClientEnv<'a>,
    algorithms: Vec<&'static str>,
    login: &Login<'_>,
    host_algorithms: &[&'static str],
    auth_read: Option<Duration>,
) -> Result<Established<'a>> {
    let admission = env.admission;
    let Greeted {
        stream,
        write_half,
        version: server_version,
    } = server;
    login
        .logger
        .debug(&format!("Remote protocol version: {server_version}"));
    let mut kex = Kex::new(Role::Client, IDENTIFICATION, &server_version, algorithms);
    kex.set_host_algorithms(admission, host_algorithms)?;
    let mut reader = PacketReader::new(stream);
    let mut writer = PacketWriter::new(write_half);
    let session_id = conn::initial_kex(&mut reader, &mut writer, &mut kex, &mut env)?;
    if let Some(name) = kex.negotiated() {
        login.logger.debug(&format!("kex: algorithm: {name}"));
    }
    let setup = reader.get_mut();
    setup.clock.stop();
    setup.stream.set_read_timeout(auth_read)?;
    let mut link = AuthLink {
        reader: &mut reader,
        writer: &mut writer,
        kex: &mut kex,
        env: &mut env,
    };
    userauth_service(&mut link)?;
    authenticate(admission, &mut link, &session_id, login)?;
    Ok(Established {
        reader,
        writer,
        kex,
        env,
    })
}

/// A command is one packet, so this is what stands between a long one and a
/// failure that names no cause.
fn check_command_length(command: &[u8]) -> Result<()> {
    if command.len() > MAX_REMOTE_COMMAND {
        return Err(Error::refused(format!(
            "remote command is too long: {} bytes, and one SSH packet carries at most {MAX_REMOTE_COMMAND}",
            command.len()
        )));
    }
    Ok(())
}

/// Everything a connection is made from: configuration, no secret.
struct Plan {
    admission: &'static td_alloc::Alloc,
    invocation: Invocation,
    options: Options,
    host: String,
    /// The host as the person named it.
    called: String,
    port: u16,
    user: String,
    files: Arc<KnownHostsFiles>,
    identity_paths: Vec<PathBuf>,
    logger: Logger,
    /// `Reconnect yes`, for a session that has what it is for.
    reconnect: bool,
}

struct Line {
    established: Established<'static>,
    /// Socket options, not a descriptor's: this handle reaches the live socket
    /// whatever owns the others by then.
    control: TcpStream,
}

/// Why there is no connection, and whether a session that had one tries again.
struct NoLine {
    again: bool,
    error: Error,
}

impl From<Error> for NoLine {
    fn from(error: Error) -> Self {
        Self {
            again: line_failed(&error),
            error,
        }
    }
}

impl From<io::Error> for NoLine {
    fn from(error: io::Error) -> Self {
        Error::Io(error).into()
    }
}

/// The line's fault or the server's going, not an answer: the next attempt may fare
/// better.
fn line_failed(error: &Error) -> bool {
    match error {
        Error::Io(error) => error.kind() != io::ErrorKind::OutOfMemory,
        _ => false,
    }
}

impl Plan {
    /// Connects, checks the host and logs in. `first` is the host key of the session's
    /// first connection, for one after it, and `terminal` who has the terminal then.
    fn line(
        &self,
        first: Option<Vec<u8>>,
        terminal: Option<&Sender<News<Line>>>,
    ) -> std::result::Result<Line, NoLine> {
        let (admission, options, logger) = (self.admission, &self.options, &self.logger);
        let (host, port, user) = (&self.host, self.port, &self.user);
        let again = first.is_some();
        // Read for this connection and gone with its authentication.
        let mut identities = Vec::new();
        for path in &self.identity_paths {
            if let Some(identity) = load_identity(admission, path, logger)? {
                if options
                    .pubkey_algorithms
                    .as_deref()
                    .unwrap_or(crate::signature::ALGORITHMS)
                    .contains(&identity.file.public().algorithm())
                {
                    td_alloc::push_in(admission, &mut identities, identity).map_err(Error::from)?;
                }
            }
        }
        let limit = connect_limit(options).or(again.then_some(ATTEMPT_LIMIT));
        let stream = connect(host, port, self.invocation.ipv6, limit)
            .map_err(|error| NoLine { again: true, error })?;
        let _ = stream.set_nodelay(true);
        apply_socket_limits(&stream, options)?;
        let auth_read = if again {
            let limit = auth_again_limit(options);
            stream.set_write_timeout(Some(limit.min(SESSION_WRITE_LIMIT)))?;
            Some(limit)
        } else {
            auth_read_limit(options)
        };
        let control = stream.try_clone()?;
        let clock = SetupClock::until(limit);
        let peer_address = stream
            .peer_addr()
            .map(|peer| peer.ip())
            .unwrap_or(IpAddr::from([0, 0, 0, 0]));
        let batch = options.batch_mode.unwrap_or(false);
        let check = HostCheck {
            name: known_hosts::host_key_name(options.host_key_alias.as_deref(), host, port),
            display_host: host.clone(),
            address: peer_address.to_string(),
            files: Arc::clone(&self.files),
            strict: options.strict.unwrap_or(Strict::Ask),
            hash: options.hash_known_hosts.unwrap_or(false),
            batch,
            logger: *logger,
            accepted: None,
            clock: clock.clone(),
        };
        let configured = options
            .host_algorithms
            .as_deref()
            .unwrap_or(crate::signature::ALGORITHMS);
        let mut preferred = [""; crate::signature::AVAILABLE.len()];
        let only;
        let host_algorithms = if let Some(first) = &first {
            only = [crate::signature::BorrowedMaterial::parse(first)?.algorithm()];
            &only
        } else if options.explicit_host_order {
            configured
        } else {
            check.preferred_host_algorithms(&mut preferred, configured)?
        };
        let env = ClientEnv {
            admission,
            random: RandomSource(File::open("/dev/random")?),
            check,
            pinned: None,
            first,
        };
        let login = Login {
            user,
            identities: &identities,
            prompts: PASSPHRASE_TRIES,
            batch,
            logger,
            terminal,
        };
        let algorithms =
            td_alloc::copy_vec(admission, options.kex.as_deref().unwrap_or(DEFAULT_KEX))
                .map_err(Error::from)?;
        let named = |error: Error| match error {
            Error::Refused(text) if text.starts_with("Permission denied") => {
                Error::refused_in(admission, format_args!("{user}@{host}: {text}"))
            }
            error if is_timeout(&error) => {
                Error::Refused(timeout_message(&self.invocation.destination))
            }
            other => other,
        };
        // Whatever answers without being an SSH server, as a hotel's network does
        // until one has logged in to it, is a line that is not there yet.
        let server = Greeted::by(stream, clock).map_err(|error| NoLine {
            again: true,
            error: named(error),
        })?;
        let established = log_in(server, env, algorithms, &login, host_algorithms, auth_read)
            .map_err(|error| NoLine {
                again: line_failed(&error),
                error: named(error),
            })?;
        logger.debug("Authenticated.");
        // The private keys have done all they will this connection.
        drop(identities);
        control.set_read_timeout(None)?;
        if self.reconnect {
            control.set_write_timeout(Some(lifeline_write_limit(options)))?;
        }
        Ok(Line {
            established,
            control,
        })
    }
}

/// The session on its first line and, with `Reconnect`, on each one after it.
fn sessions(plan: Arc<Plan>) -> Result<i32> {
    let mut line = plan.line(None, None).map_err(|no| no.error)?;
    let mut chase = Chase::new();
    let mut guard = None;
    loop {
        let began = Instant::now();
        let peer = line.control.peer_addr().ok();
        let mut key = line.established.env.pinned.take();
        line.established.env.pinned = match &key {
            Some(key) => Some(td_alloc::copy_vec(plan.admission, key)?),
            None => None,
        };
        let (kept, slept) = match session_loop(line, &plan, guard.take())? {
            Closed::Ended(status) => return Ok(status),
            Closed::Lost { guard, slept } => (guard, slept),
        };
        let lost = Lost {
            host: &plan.called,
            logger: &plan.logger,
            cooked: kept.saved,
            peer,
            slept,
            settled: began.elapsed() >= SETTLED,
        };
        let first = key.take().unwrap_or_default();
        let found = lost.chase(&mut chase, |news| {
            let first = td_alloc::copy_vec(plan.admission, &first)?;
            let plan = Arc::clone(&plan);
            thread::Builder::new().spawn(move || {
                let _ = news.send(match plan.line(Some(first), Some(&news)) {
                    Ok(line) => News::Connected(line),
                    Err(NoLine { again: true, error }) => News::Failed(error),
                    Err(NoLine { error, .. }) => News::Refused(error),
                });
            })?;
            Ok(())
        })?;
        match found {
            Some(found) => line = found,
            None => return Ok(INTERRUPTED),
        }
        guard = Some(kept);
    }
}

pub fn run(admission: &'static td_alloc::Alloc, mut invocation: Invocation) -> Result<i32> {
    if let Some(command) = &invocation.command {
        check_command_length(command)?;
    }
    let (_, original_host, _) = lowered_destination(&invocation.destination)?;
    let (home, local_user) = local_identity(|name| std::env::var_os(name), caller_passwd_entry);
    let no_user = || match caller_uid() {
        Ok(uid) => Error::refused(format!("No user exists for uid {uid}")),
        Err(error) => error,
    };
    let local_name = local_user.as_deref().unwrap_or_default().to_string();
    let mut options = std::mem::take(&mut invocation.options);
    read_configuration(
        admission,
        &mut options,
        invocation.config_file.as_deref(),
        &original_host,
        &home,
    )?;
    options.validate()?;

    // Whatever a `HostName` supplied is recorded as much as a destination is.
    let host = checked_host(&target_host(&options, &original_host))?;
    let port = options.port.unwrap_or(22);
    let user = match options.user.clone().or(local_user) {
        Some(user) => user,
        None => return Err(no_user()),
    };
    let names = Names {
        admission,
        home: &home,
        host: &host,
        original_host: &original_host,
        remote_user: &user,
        local_user: &local_name,
        port,
    };
    if let Some(configured) = options.remote_command() {
        if invocation.command.is_some() {
            return Err(Error::refused(
                "Cannot execute command-line and remote command.",
            ));
        }
        let command = names
            .command(configured, options.host_key_alias.as_deref())?
            .into_bytes();
        check_command_length(&command)?;
        invocation.command = Some(command);
    }
    if invocation.dump_config {
        return Ok(dump_config(
            admission,
            &invocation,
            &options,
            &host,
            &user,
            port,
        ));
    }

    let level = if invocation.quiet {
        LogLevel::Quiet
    } else if invocation.verbosity > 0 {
        LogLevel::Debug
    } else {
        options.log_level.unwrap_or(LogLevel::Info)
    };
    let logger = Logger { level };

    let expand = |value: &str| names.path(value);
    let user_files = known_hosts_files(
        admission,
        options.user_known_hosts.as_ref(),
        &["~/.ssh/known_hosts", "~/.ssh/known_hosts2"],
        expand,
    )?;
    let global_files = known_hosts_files(
        admission,
        options.global_known_hosts.as_ref(),
        &["/etc/ssh/ssh_known_hosts", "/etc/ssh/ssh_known_hosts2"],
        expand,
    )?;
    let identity_paths = identity_paths(admission, &invocation.identity_args, &options, expand)?;
    let terminal = !invocation.stdin_null && sys::is_terminal(io::stdin());
    let reconnect = options.reconnect == Some(true);
    let suited = options.remote_command().is_some()
        && !invocation.no_session
        && terminal
        && decide_tty(&invocation, &options, terminal).request;
    if reconnect && !suited {
        logger.debug("Reconnect: only for a RemoteCommand with a terminal at both ends");
    }
    sessions(Arc::new(Plan {
        admission,
        host: td_alloc::string_in(admission, &host)?,
        called: original_host,
        port,
        user,
        files: Arc::new(KnownHostsFiles {
            user: user_files,
            global: global_files,
        }),
        identity_paths,
        logger,
        reconnect: reconnect && suited,
        invocation,
        options,
    }))
}

fn dump_config(
    admission: &td_alloc::Alloc,
    invocation: &Invocation,
    options: &Options,
    host: &str,
    user: &str,
    port: u16,
) -> i32 {
    let mut out = format!("user {user}\nhostname {host}\nport {port}\n");
    if options.reconnect == Some(true) {
        if td_alloc::push_str_in(admission, &mut out, "reconnect yes\n").is_err() {
            return EXIT_FAILURE;
        }
    }
    if let (Some(_), Some(command)) = (options.remote_command(), &invocation.command) {
        let command = String::from_utf8_lossy(command);
        let line = format_args!("remotecommand {command}\n");
        if td_alloc::write_fmt_in(admission, &mut out, line).is_err() {
            return EXIT_FAILURE;
        }
    }
    for name in options.kex.as_deref().unwrap_or(DEFAULT_KEX) {
        out.push_str(&format!("kexalgorithms {name}\n"));
    }
    out.push_str(&format!(
        "ciphers {CIPHER}\nhostkeyalgorithms {}\npubkeyacceptedalgorithms {}\n",
        crate::signature::NameList(
            options
                .host_algorithms
                .as_deref()
                .unwrap_or(crate::signature::ALGORITHMS)
        ),
        crate::signature::NameList(
            options
                .pubkey_algorithms
                .as_deref()
                .unwrap_or(crate::signature::ALGORITHMS)
        )
    ));
    match primary_output(&out) {
        Ok(()) => 0,
        Err(_) => EXIT_FAILURE,
    }
}

/// What ended a session that nothing failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ending {
    ChannelClosed,
    /// The user's `~.`, which reads as no remote success whatever came before.
    Escaped,
}

fn session_status(ending: Ending, exit_code: Option<i32>) -> i32 {
    match ending {
        Ending::Escaped => EXIT_FAILURE,
        Ending::ChannelClosed => exit_code.unwrap_or(EXIT_FAILURE),
    }
}

/// The environment `SendEnv`'s patterns select, of valid names only.
fn selected_env(
    patterns: &[String],
    environment: impl Iterator<Item = (OsString, OsString)>,
) -> Vec<(String, Vec<u8>)> {
    environment
        .filter_map(|(name, value)| {
            let name = name.into_string().ok()?;
            let wanted = valid_env_name(&name) && patterns.iter().any(|p| glob(p, &name));
            wanted.then(|| (name, value.into_vec()))
        })
        .collect()
}

/// As OpenSSH's check: anything else a server's shell could not name anyway.
fn valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// How a session on one connection came to its end.
enum Closed {
    Ended(i32),
    /// The line is gone and the session may not be. The terminal is raw still, with
    /// its modes put back, and nothing else reads it.
    Lost {
        guard: TerminalGuard,
        slept: bool,
    },
}

fn ask_for_an_answer<W: Write, E: KexEnvironment>(conn: &mut Conn<W, E>) -> Result<()> {
    let mut probe = Writer::message(msg::GLOBAL_REQUEST);
    probe.str("keepalive@openssh.com").bool(true);
    conn.send(probe.into_vec())
}

fn session_loop(line: Line, plan: &Plan, guard: Option<TerminalGuard>) -> Result<Closed> {
    let Line {
        established,
        control,
    } = line;
    let (invocation, options, logger) = (&plan.invocation, &plan.options, plan.logger);
    let Established {
        reader,
        writer,
        kex,
        env,
    } = established;
    let mut lifeline = plan.reconnect.then(|| {
        let (ask_after, patience) = lifeline_seconds(options);
        let ends = control.peer_addr().ok();
        let ours = control.local_addr().ok().map(|ours| ours.ip());
        Lifeline::new(ask_after, patience, ends.zip(ours))
    });
    let reading = Arc::new(Reading::default());
    let (events, receiver) = conn::event_channel();
    let ending = control.try_clone()?;
    let rx_keys = conn::spawn_reader(reader, events.clone(), move || {
        let _ = ending.shutdown(Shutdown::Both);
    });
    let mut conn = Conn::new(writer, rx_keys, kex, env, events.flow().clone());
    if let Some(limit) = options.rekey_limit {
        conn.limit_rekey_bytes(limit);
    }

    let stdin_null = invocation.stdin_null;
    let no_session = invocation.no_session;
    let stdin_is_tty = !stdin_null && sys::is_terminal(io::stdin());
    let tty = decide_tty(invocation, options, stdin_is_tty);
    let want_tty = !no_session && tty.request;
    let term = std::env::var("TERM").unwrap_or_else(|_| "dumb".to_string());
    // An authenticated destination for peers whose shells never set a
    // title. Do this before their first byte and only on the initial line.
    if want_tty
        && stdin_is_tty
        && guard.is_none()
        && term == "td-term"
        && sys::is_terminal(io::stdout())
    {
        let title = crate::title::Title::new(format_args!("{} [ssh]", plan.called));
        let _ = primary_output(title.sequence());
    }
    if !no_session && tty.no_terminal {
        logger.info("Pseudo-terminal will not be allocated because stdin is not a terminal.");
    }
    let size = sys::window_size(io::stdin()).unwrap_or(sys::Winsize {
        rows: 24,
        columns: 80,
        width: 0,
        height: 0,
    });
    let window_stop = Arc::new(AtomicBool::new(false));
    let escaped = Arc::new(AtomicBool::new(false));

    let start_stdin: Option<StdinStarter> = if stdin_null || no_session {
        None
    } else {
        let events = events.clone();
        let window_stop = window_stop.clone();
        let escaped = escaped.clone();
        let control = control.try_clone()?;
        let keys = plan.reconnect.then(|| Arc::clone(&reading));
        Some(Box::new(move |max_packet, credit, cooked| {
            if cooked.is_some() {
                spawn_window_watcher(events.clone(), size, window_stop);
            }
            match cooked {
                Some(cooked) => {
                    let exit = EscapeExit {
                        events: events.clone(),
                        escaped,
                        control,
                        cooked,
                    };
                    let direct = Direct {
                        credit: credit.clone(),
                        max_packet,
                    };
                    let filter = EscapeFilter::new(DEFAULT_ESCAPE);
                    let input = match keys {
                        Some(reading) => {
                            EscapingStdin::spawn(Keys::new(reading), filter, exit, direct)
                        }
                        None => EscapingStdin::spawn(Patient(io::stdin()), filter, exit, direct),
                    };
                    conn::spawn_source(input, SESSION_CHANNEL, false, max_packet, credit, events);
                }
                None => {
                    conn::spawn_source(
                        Patient(io::stdin()),
                        SESSION_CHANNEL,
                        false,
                        max_packet,
                        credit,
                        events,
                    );
                }
            }
        }))
    };
    let (stdout, stdout_handle) = conn::spawn_sink(
        crate::error::stdout_writer().map_err(Error::Stdout)?,
        SESSION_CHANNEL,
        WhenBroken::Report,
        events.clone(),
    );
    let (stderr, stderr_handle) = conn::spawn_sink(
        Patient(io::stderr()),
        SESSION_CHANNEL,
        WhenBroken::Discard,
        events.clone(),
    );
    let send_env = selected_env(&options.send_env, std::env::vars_os());

    let mut session = Session {
        peer_channel: None,
        credit: None,
        window: LocalWindow::default(),
        stdout: Some(stdout),
        stderr: Some(stderr),
        handles: [stdout_handle, stderr_handle]
            .into_iter()
            .flatten()
            .collect(),
        exit_code: None,
        want_tty,
        stdin_is_tty,
        guard,
        modes: plan.reconnect.then(Modes::default),
        max_packet: CHANNEL_MAX_PACKET,
        start_stdin,
        stdin_null,
        command: invocation.command.clone(),
        env: send_env,
        term,
        size,
        pending: VecDeque::new(),
        stdout_broken: false,
        logger,
    };

    let mut opening = if no_session {
        Ok(())
    } else {
        conn.send(Session::open_message())
    };
    if lifeline.is_some() || options.server_alive_interval.is_some_and(|value| value > 0) {
        spawn_ticker(events.clone(), TICK)?;
    }
    drop(events);

    let alive_interval = options
        .server_alive_interval
        .filter(|value| *value > 0)
        .map(Duration::from_secs);
    let alive_max = options
        .server_alive_count_max
        .unwrap_or(DEFAULT_ALIVE_COUNT);
    let mut alive_misses = 0u32;
    let mut last_probe = Instant::now();
    let mut last_seen = conn.arrivals();

    let mut stdout_failure = None;
    let outcome = loop {
        if let Err(error) = std::mem::replace(&mut opening, Ok(())) {
            break Err(error);
        }
        let Ok(event) = receiver.recv() else {
            break Err(Error::protocol("the connection loop lost its events"));
        };
        match event {
            Event::Packet { payload, seq } => match conn.on_packet(payload) {
                Ok(Some(message)) => match session.on_message(&message, seq, &mut conn) {
                    Ok(true) => break Ok(Ending::ChannelClosed),
                    Ok(false) => {}
                    Err(error) => break Err(error),
                },
                Ok(None) => {}
                Err(error) => break Err(error),
            },
            Event::TransportEnded(error) => break Err(error),
            Event::Output { data, .. } => {
                if let Some(peer) = session.peer_channel {
                    let mut message = Writer::message(msg::CHANNEL_DATA);
                    message.u32(peer).string(&data);
                    if let Err(error) = conn.send(message.into_vec()) {
                        break Err(error);
                    }
                }
                if let Some(lifeline) = &mut lifeline {
                    if lifeline.key() == Step::Ask {
                        if let Err(error) = ask_for_an_answer(&mut conn) {
                            break Err(error);
                        }
                    }
                }
            }
            Event::OutputEof { .. } => {
                if let Some(peer) = session.peer_channel {
                    let mut message = Writer::message(msg::CHANNEL_EOF);
                    message.u32(peer);
                    if let Err(error) = conn.send(message.into_vec()) {
                        break Err(error);
                    }
                }
            }
            Event::Consumed { bytes, .. } => {
                if let Err(error) = session.grant_window(bytes as usize, &mut conn) {
                    break Err(error);
                }
            }
            Event::WindowChanged {
                columns,
                rows,
                width,
                height,
            } => {
                if let Some(peer) = session.peer_channel {
                    let mut request = channel_request(peer, "window-change", false);
                    request.u32(columns).u32(rows).u32(width).u32(height);
                    if let Err(error) = conn.send(request.into_vec()) {
                        break Err(error);
                    }
                }
            }
            Event::Tick => {
                if let Some(lifeline) = &mut lifeline {
                    match lifeline.tick(conn.arrivals()) {
                        Step::Nothing => {}
                        Step::Ask => {
                            if let Err(error) = ask_for_an_answer(&mut conn) {
                                break Err(error);
                            }
                        }
                        Step::Lost => break Err(io::Error::from(io::ErrorKind::TimedOut).into()),
                    }
                    continue;
                }
                let Some(interval) = alive_interval else {
                    continue;
                };
                if conn.arrivals() != last_seen {
                    last_seen = conn.arrivals();
                    alive_misses = 0;
                    last_probe = Instant::now();
                }
                if last_probe.elapsed() >= interval {
                    last_probe = Instant::now();
                    alive_misses = alive_misses.saturating_add(1);
                    if alive_misses > alive_max {
                        session
                            .logger
                            .info(&timeout_message(&invocation.destination));
                        break Err(Error::Disconnected(String::new()));
                    }
                    if let Err(error) = ask_for_an_answer(&mut conn) {
                        break Err(error);
                    }
                }
            }
            Event::SinkBroken { error, .. } if error.kind() != io::ErrorKind::BrokenPipe => {
                stdout_failure = Some(error);
                break Ok(Ending::ChannelClosed);
            }
            Event::SinkBroken { .. } => {
                if let Err(error) = session.on_stdout_broken(&mut conn) {
                    break Err(error);
                }
            }
            Event::EscapeDisconnect => break Ok(Ending::Escaped),
            Event::ChildExited { .. } => {}
        }
    };
    window_stop.store(true, Ordering::Relaxed);
    if let Some(credit) = &session.credit {
        credit.close();
    }
    session.stdout = None;
    session.stderr = None;
    let handles = std::mem::take(&mut session.handles);
    // A connection that ended under a blocked write left its last words in the queue.
    let lost = outcome.is_err();
    // One, not a list: a peer can keep sending for as long as a stalled sink holds
    // this wait open.
    let mut report = None;
    let mut dropped_output = false;
    let mut closed = false;
    let mut transport_end = None;
    // The terminal of a session that may go on elsewhere stays raw: what is typed
    // meanwhile is no command for the shell that ran this.
    let kept =
        lifeline.is_some() && session.exit_code.is_none() && outcome.as_ref().is_err_and(line_lost);
    let mut look = |event| match event {
        Event::Packet { payload, .. } if lost => {
            dropped_output |= matches!(
                payload.first(),
                Some(&(msg::CHANNEL_DATA | msg::CHANNEL_EXTENDED_DATA))
            );
            closed |= payload.first() == Some(&msg::CHANNEL_CLOSE);
            if let Some(found) = ExitReport::in_packet(&payload) {
                report = Some(found);
            }
        }
        Event::TransportEnded(error) if lost => transport_end = Some(error),
        Event::SinkBroken { error, .. } if error.kind() != io::ErrorKind::BrokenPipe => {
            stdout_failure = Some(error);
        }
        _ => {}
    };
    finish_output(
        || {
            if let Some(guard) = session.guard.as_mut().filter(|_| !kept) {
                guard.restore();
            }
        },
        handles,
        &receiver,
        &EscapeWait {
            escaped: &escaped,
            patience: FAREWELL_WRITE,
        },
        &mut look,
    );
    // The write that the reader's shutdown broke can be back before the reader has said
    // why.
    while let Some(event) = receiver.recv_until_ended() {
        look(event);
    }
    // The sinks are closed by now, so output in that queue has nowhere to go, and a
    // success on top of it would say the command's output had all arrived.
    if let Some(error) = stdout_failure {
        return Err(Error::Stdout(error));
    }
    if dropped_output {
        session.exit_code = None;
        if !kept && !escaped.load(Ordering::SeqCst) {
            session
                .logger
                .info("Output after the connection failed was lost");
        }
    } else if let Some(report) = report {
        session.on_exit_report(report);
    }
    session
        .logger
        .debug(&format!("rekeyed {} times", conn.completed_rekeys()));
    // Whatever the wait for the core ended in, this is why it ended.
    let outcome = if escaped.load(Ordering::SeqCst) {
        Ok(Ending::Escaped)
    } else {
        // The write failing was the reader closing the socket on this, which may have
        // been a server that had already closed the session and said all it had.
        match (outcome, transport_end) {
            (Err(Error::Io(_)), _) if closed && !dropped_output => Ok(Ending::ChannelClosed),
            (Err(Error::Io(_)), Some(ended)) => Err(ended),
            (outcome, _) => outcome,
        }
    };
    if kept && session.exit_code.is_none() && outcome.as_ref().is_err_and(line_lost) {
        let _ = control.shutdown(Shutdown::Both);
        reading.stop.store(true, Ordering::SeqCst);
        let until = Instant::now() + KEYS_LAST_READ;
        while reading.on.load(Ordering::SeqCst) && Instant::now() < until {
            thread::sleep(DRAIN_POLL);
        }
        if let (Some(mut lifeline), Some(guard), Some(modes)) =
            (lifeline, session.guard.take(), &mut session.modes)
        {
            modes
                .reset(&mut crate::error::stdout_writer().map_err(Error::Stdout)?)
                .map_err(Error::Stdout)?;
            if escaped.load(Ordering::SeqCst) {
                return Ok(Closed::Ended(EXIT_FAILURE));
            }
            return Ok(Closed::Lost {
                guard,
                slept: lifeline.slept(),
            });
        }
    }
    if let Some(guard) = &mut session.guard {
        guard.restore();
    }
    match outcome {
        Ok(ending) => {
            let _ = control.set_write_timeout(Some(FAREWELL_WRITE));
            conn.disconnect(msg::DISCONNECT_BY_APPLICATION, "disconnected by user");
            Ok(Closed::Ended(session_status(ending, session.exit_code)))
        }
        Err(error) => lost_connection(
            error,
            session.exit_code,
            &session.logger,
            &invocation.destination,
        )
        .map(Closed::Ended),
    }
}

/// Whether the session behind this may still be there. A server that says it is going,
/// as one that restarts does, ended the line and not what `RemoteCommand` enters.
fn line_lost(error: &Error) -> bool {
    line_failed(error) || matches!(error, Error::Disconnected(_))
}

/// The connection ended unasked. A command whose status has arrived has finished,
/// whatever then happened to the connection, and what it said stands.
fn lost_connection(
    error: Error,
    exit_code: Option<i32>,
    logger: &Logger,
    destination: &str,
) -> Result<i32> {
    let status = exit_code.unwrap_or(EXIT_FAILURE);
    match error {
        Error::Disconnected(text) if text.is_empty() => Ok(status),
        Error::Io(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            logger.info("Connection closed by remote host");
            Ok(status)
        }
        error if is_timeout(&error) => {
            logger.info(&timeout_message(destination));
            Ok(status)
        }
        error @ (Error::Io(_) | Error::Disconnected(_)) if exit_code.is_some() => {
            logger.info(&error.to_string());
            Ok(status)
        }
        error => Err(error),
    }
}

/// Whether to ask for a PTY, and whether one was asked for that stdin cannot
/// back, which OpenSSH says aloud.
#[derive(Debug, PartialEq, Eq)]
struct TtyChoice {
    request: bool,
    no_terminal: bool,
}

/// `-t`/`-T`, then `RequestTTY`, against what stdin is, as OpenSSH decides. Only
/// `-tt` and `force` ask without a terminal behind it. `options` are the merged ones:
/// `run` has taken the invocation's own by then.
fn decide_tty(invocation: &Invocation, options: &Options, stdin_is_tty: bool) -> TtyChoice {
    let wanted = TtyChoice {
        request: stdin_is_tty,
        no_terminal: !stdin_is_tty,
    };
    let settled = |request: bool| TtyChoice {
        request,
        no_terminal: false,
    };
    if invocation.no_tty {
        return settled(false);
    }
    if invocation.force_tty >= 2 {
        return settled(true);
    }
    if invocation.force_tty == 1 {
        return wanted;
    }
    match options.request_tty.unwrap_or(RequestTty::Auto) {
        RequestTty::No => settled(false),
        RequestTty::Force => settled(true),
        RequestTty::Yes => wanted,
        RequestTty::Auto => settled(invocation.command.is_none() && stdin_is_tty),
    }
}

fn spawn_ticker(events: conn::EventSender, every: Duration) -> io::Result<()> {
    thread::Builder::new().spawn(move || loop {
        thread::sleep(every);
        if events.send(Event::Tick).is_err() {
            return;
        }
    })?;
    Ok(())
}

/// A polling thread rather than a signal handler: no `sigaction` surface. With
/// no thread to be had, the size just stays what the server was first told.
fn spawn_window_watcher(events: conn::EventSender, initial: sys::Winsize, stop: Arc<AtomicBool>) {
    let _ = thread::Builder::new().spawn(move || {
        let stdin = io::stdin();
        let fd = stdin.as_fd();
        let mut last = initial;
        while !stop.load(Ordering::Relaxed) {
            thread::sleep(WINDOW_POLL);
            let Ok(size) = sys::window_size(fd) else {
                continue;
            };
            if size != last {
                last = size;
                let event = Event::WindowChanged {
                    columns: u32::from(size.columns),
                    rows: u32::from(size.rows),
                    width: u32::from(size.width),
                    height: u32::from(size.height),
                };
                if events.send(event).is_err() {
                    return;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]
    use super::*;
    use crate::kex::{self, ed25519_signature_blob_in, HOST_KEY_ALGORITHM};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc;
    use std::sync::Mutex;
    use td_primitives::curve25519::ed25519;

    /// How long a test waits for what should end at once; a hang is a failure.
    const LIMIT: Duration = Duration::from_secs(20);

    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

    fn strings(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn parsed(args: &[&str]) -> Invocation {
        match parse_args(&UNLIMITED, &strings(args)).unwrap() {
            Parsed::Run(invocation) => *invocation,
            Parsed::PrintAndExit(_) => panic!("expected a run"),
        }
    }

    fn quiet() -> Logger {
        Logger {
            level: LogLevel::Quiet,
        }
    }

    #[test]
    fn command_line_and_config_share_the_algorithm_allowance() {
        let args = strings(&["-o", "HostKeyAlgorithms=ssh-ed25519", "h"]);
        for attempts in 0..=2 {
            let admission = td_alloc::Alloc::new(attempts);
            let parsed = parse_args(&admission, &args);
            if attempts == 0 {
                assert!(
                    matches!(parsed, Err(Error::Io(e)) if e.kind() == io::ErrorKind::OutOfMemory)
                );
                continue;
            }
            let Parsed::Run(mut invocation) = parsed.unwrap() else {
                panic!("expected an invocation");
            };
            let options = &mut invocation.options;
            let result = options.read_text(
                &admission,
                "PubkeyAcceptedAlgorithms ssh-ed25519",
                "h",
                "config",
            );
            if attempts == 1 {
                assert!(
                    matches!(result, Err(Error::Io(e)) if e.kind() == io::ErrorKind::OutOfMemory)
                );
                assert!(options.pubkey_algorithms.is_none());
            } else {
                result.unwrap();
                assert_eq!(options.host_algorithms, options.pubkey_algorithms);
                options.validate().unwrap();
            }
        }
    }

    #[test]
    fn git_style_invocations_parse() {
        let invocation = parsed(&[
            "-o",
            "SendEnv=GIT_PROTOCOL",
            "-p",
            "2222",
            "git@example",
            "git-upload-pack 'x.git'",
        ]);
        assert_eq!(invocation.options.port, Some(2222));
        assert_eq!(invocation.destination, "git@example");
        assert_eq!(
            invocation.command.as_deref(),
            Some(&b"git-upload-pack 'x.git'"[..])
        );
        assert_eq!(invocation.options.send_env, ["GIT_PROTOCOL"]);
    }

    /// Each pinned from stock `ssh -G`, whose rule is the first obtained value.
    #[test]
    fn the_first_user_and_port_given_win_in_command_line_order() {
        for (args, user, port) in [
            (&["-p", "1", "-p", "2", "h"][..], None, Some(1)),
            (&["-p", "1", "h", "-p", "2"], None, Some(1)),
            (&["-o", "Port=1", "-p", "2", "h"], None, Some(1)),
            (&["-p", "2", "-o", "Port=1", "h"], None, Some(2)),
            (&["-o", "Port=1", "-o", "Port=2", "h"], None, Some(1)),
            // A later one is not even parsed.
            (&["-p", "1", "-p", "bad", "h"], None, Some(1)),
            (&["-o", "Port=1", "-p", "bad", "h"], None, Some(1)),
            (&["-l", "a", "-l", "b", "h"], Some("a"), None),
            (&["-o", "User=a", "-l", "b", "h"], Some("a"), None),
            (&["-l", "b", "-o", "User=a", "h"], Some("b"), None),
            // The destination's own count where it stands.
            (&["-l", "b", "d@h"], Some("b"), None),
            (&["d@h", "-l", "b"], Some("d"), None),
            (&["-o", "User=c", "d@h"], Some("c"), None),
            (&["d@h", "-o", "User=c"], Some("d"), None),
            (&["-p", "6", "ssh://d@h:5"], Some("d"), Some(6)),
            (&["ssh://d@h:5", "-p", "6"], Some("d"), Some(5)),
            (&["-l", "b", "ssh://d@h:5"], Some("b"), Some(5)),
            (&["ssh://d@h:5", "-l", "b"], Some("d"), Some(5)),
            (&["ssh://h:5", "-o", "Port=6"], None, Some(5)),
            (&["-o", "Port=6", "ssh://h:5"], None, Some(6)),
        ] {
            let invocation = parsed(args);
            assert_eq!(invocation.options.user.as_deref(), user, "{args:?}");
            assert_eq!(invocation.options.port, port, "{args:?}");
        }
        assert!(parse_args(&UNLIMITED, &["-p".into(), "bad".into(), "h".into()]).is_err());
    }

    /// The exception, as stock: the last `-F`.
    #[test]
    fn the_last_config_file_wins() {
        let invocation = parsed(&["-F", "one", "-F", "two", "h"]);
        assert_eq!(invocation.config_file, Some(PathBuf::from("two")));
    }

    #[test]
    fn options_may_follow_the_destination_and_stop_at_the_command() {
        let invocation = parsed(&["host", "-l", "user", "cmd", "-x", "arg"]);
        assert_eq!(invocation.options.user.as_deref(), Some("user"));
        assert_eq!(invocation.command.as_deref(), Some(&b"cmd -x arg"[..]));
    }

    #[test]
    fn a_remote_command_is_carried_as_bytes_and_the_rest_must_be_text() {
        let bytes = |raw: &[u8]| OsString::from_vec(raw.to_vec());
        let mut args = strings(&["h"]);
        args.push(bytes(b"\xff\xfe"));
        args.push(bytes(b"-\xc3"));
        let Parsed::Run(invocation) = parse_args(&UNLIMITED, &args).unwrap() else {
            panic!("expected a run");
        };
        assert_eq!(invocation.command.as_deref(), Some(&b"\xff\xfe -\xc3"[..]));
        // After `--`, likewise.
        let mut args = strings(&["--", "h"]);
        args.push(bytes(b"\xff"));
        let Parsed::Run(invocation) = parse_args(&UNLIMITED, &args).unwrap() else {
            panic!("expected a run");
        };
        assert_eq!(invocation.command.as_deref(), Some(&b"\xff"[..]));
        // An option, its value and the destination have to be text.
        for raw in [
            vec![bytes(b"\xff")],
            vec![bytes(b"-p\xff"), bytes(b"h")],
            vec![OsString::from("-l"), bytes(b"\xff"), OsString::from("h")],
        ] {
            let error = parse_args(&UNLIMITED, &raw).err().unwrap().to_string();
            assert!(error.contains("not UTF-8"), "{error}");
        }
    }

    #[test]
    fn attached_values_clusters_and_no_ops_parse() {
        let invocation = parsed(&["-Tqax", "-p22", "-oBatchMode=yes", "-Fconf", "-iid", "h"]);
        assert!(invocation.no_tty && invocation.quiet);
        assert_eq!(invocation.options.port, Some(22));
        assert_eq!(invocation.options.batch_mode, Some(true));
        assert_eq!(invocation.config_file, Some(PathBuf::from("conf")));
        assert_eq!(invocation.identity_args, ["id"]);
    }

    #[test]
    fn a_flag_td_ssh_does_not_have_is_refused() {
        for flag in [
            "-L", "-R", "-D", "-A", "-J", "-W", "-X", "-Y", "-C", "-Q", "-k", "-e", "-Z",
        ] {
            let error = parse_args(&UNLIMITED, &strings(&[flag, "h"]))
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains("unknown option"), "{flag}: {error}");
        }
    }

    #[test]
    fn the_last_address_family_wins_and_a_is_forward_agent_no() {
        assert_eq!(parsed(&["h"]).ipv6, None);
        assert_eq!(parsed(&["-4", "-6", "h"]).ipv6, Some(true));
        assert_eq!(parsed(&["-6", "-4", "h"]).ipv6, Some(false));
        let mut invocation = parsed(&["-a", "h"]);
        invocation
            .options
            .read_text(&UNLIMITED, "ForwardAgent yes\n", "h", "test")
            .unwrap();
        assert!(Options::default()
            .read_text(&UNLIMITED, "ForwardAgent yes\n", "h", "test")
            .is_err());
    }

    #[test]
    fn t_and_big_t_override_request_tty() {
        let with = |args: &[&str], request: &str| {
            let mut invocation = parsed(args);
            invocation
                .options
                .read_text(&UNLIMITED, &format!("RequestTTY {request}\n"), "h", "test")
                .unwrap();
            decide_tty(&invocation, &invocation.options, false).request
        };
        assert!(with(&["h"], "force"));
        assert!(!with(&["-T", "h"], "force"));
        assert!(!with(&["h"], "no"));
        assert!(with(&["-tt", "h"], "no"));
    }

    #[test]
    fn no_port_is_zero_on_the_command_line_or_in_a_url() {
        for args in [&["-p", "0", "h"][..], &["-p0", "h"], &["-o", "Port=0", "h"]] {
            assert!(parse_args(&UNLIMITED, &strings(args)).is_err(), "{args:?}");
        }
        assert!(parse_destination("ssh://h:0").is_err());
        assert_eq!(parse_destination("ssh://h:1").unwrap().2, Some(1));
    }

    #[test]
    fn destinations_parse_and_a_leading_dash_is_refused() {
        assert_eq!(
            parse_destination("u@h").unwrap(),
            (Some("u".into()), "h".into(), None)
        );
        assert_eq!(
            parse_destination("ssh://u@h:2222/").unwrap(),
            (Some("u".into()), "h".into(), Some(2222))
        );
        assert_eq!(
            parse_destination("ssh://[::1]:2222").unwrap(),
            (None, "::1".into(), Some(2222))
        );
        assert_eq!(parse_destination("h").unwrap(), (None, "h".into(), None));
        // A leading dash reaches here only through user@-host or a URL.
        assert!(parse_destination("u@-oProxyCommand=x").is_err());
        assert!(parse_destination("ssh://-oProxyCommand=x").is_err());
        assert!(parse_destination("h ost").is_err());
        assert!(parse_destination("").is_err());
    }

    #[test]
    fn a_hashed_pin_holds_whatever_case_the_host_is_typed_in() {
        let (user, host, _) = lowered_destination("MixedUser@HoSt.Example").unwrap();
        // Only the host folds: an account name is case-sensitive.
        assert_eq!(user.as_deref(), Some("MixedUser"));
        assert_eq!(host, "host.example");
        let line = known_hosts::new_line("host.example", HOST_KEY_ALGORITHM, "KEY", Some(&[7; 20]));
        assert_eq!(
            known_hosts::lookup(&line, &host, HOST_KEY_ALGORITHM, "KEY"),
            Lookup::Match
        );
        // A HostName reaches the lookup too.
        let mut options = Options::default();
        options
            .apply_option(&UNLIMITED, "HostName %h.Other.EXAMPLE")
            .unwrap();
        assert_eq!(target_host(&options, &host), "host.example.other.example");
    }

    #[test]
    fn the_escape_filter_acts_only_at_line_start() {
        let run = |input: &[u8]| {
            let mut filter = EscapeFilter::new(DEFAULT_ESCAPE);
            let mut output = Vec::new();
            let disconnect = filter.filter(input, &mut output);
            (output, disconnect)
        };
        assert_eq!(run(b"~."), (Vec::new(), true));
        assert_eq!(run(b"a~."), (b"a~.".to_vec(), false));
        assert_eq!(run(b"a\r~."), (b"a\r".to_vec(), true));
        assert_eq!(run(b"~~."), (b"~.".to_vec(), false));
        assert_eq!(run(b"~x"), (b"~x".to_vec(), false));
        // Split across reads, the state carries.
        let mut filter = EscapeFilter::new(DEFAULT_ESCAPE);
        let mut output = Vec::new();
        assert!(!filter.filter(b"~", &mut output));
        assert!(filter.filter(b".", &mut output));
    }

    #[test]
    fn a_reconnections_login_always_has_a_limit() {
        let limit = |settings: &[&str]| {
            let mut options = Options::default();
            for setting in settings {
                options.apply_option(&UNLIMITED, setting).unwrap();
            }
            auth_again_limit(&options).as_secs()
        };
        assert_eq!(limit(&[]), 10);
        assert_eq!(limit(&["ConnectTimeout 60"]), 60);
        // As on the first connection, where that is shorter.
        assert_eq!(limit(&["ConnectTimeout 4"]), 4);
        assert_eq!(limit(&["ServerAliveInterval 2"]), 6);
        assert_eq!(limit(&["ServerAliveInterval 60"]), 10);
        assert_eq!(limit(&["ServerAliveInterval 60", "ConnectTimeout 4"]), 10);
    }

    #[test]
    fn no_setting_lets_a_write_of_a_reconnecting_session_wait_longer_than_any_other() {
        let limit = |settings: &[&str]| {
            let mut options = Options::default();
            for setting in settings {
                options.apply_option(&UNLIMITED, setting).unwrap();
            }
            lifeline_write_limit(&options).as_secs()
        };
        assert_eq!(limit(&[]), 15);
        assert_eq!(limit(&["ServerAliveInterval 2"]), 6);
        assert_eq!(limit(&["ServerAliveInterval 900"]), 900);
        assert_eq!(
            limit(&["ServerAliveInterval 60", "ServerAliveCountMax 1000"]),
            900
        );
    }

    #[test]
    fn a_later_connection_is_as_strict_as_the_first() {
        let dir = td_fs::TempDir::new("td-ssh-again").unwrap();
        let file = dir.path().join("known_hosts");
        let blob = kex::ed25519_public_blob(&[1; 32]);
        let refused = |strict: Strict| {
            check_for(strict, vec![file.clone()])
                .check_again(&blob, &blob)
                .err()
                .map(|error| error.to_string())
        };
        // The host's line is gone since the first connection.
        for strict in [Strict::Ask, Strict::AcceptNew, Strict::No] {
            assert_eq!(refused(strict), None);
        }
        assert_eq!(
            refused(Strict::Yes).as_deref(),
            Some("Host key verification failed.")
        );
        fs::write(&file, format!("h ssh-ed25519 {}\n", base64(&blob))).unwrap();
        assert_eq!(refused(Strict::Yes), None);
    }

    /// A pipe can be read once: a second reading finds no line, and would let the key in.
    #[test]
    fn a_later_connection_reads_known_hosts_once() {
        let blob = kex::ed25519_public_blob(&[1; 32]);
        use std::os::fd::AsRawFd;
        let (reader, mut writer) = io::pipe().unwrap();
        writeln!(writer, "@revoked h ssh-ed25519 {}", base64(&blob)).unwrap();
        drop(writer);
        let path = PathBuf::from(format!("/proc/self/fd/{}", reader.as_raw_fd()));
        let error = check_for(Strict::AcceptNew, vec![path])
            .check_again(&blob, &blob)
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "Host key verification failed.");
    }

    #[test]
    fn the_escape_filter_uses_the_configured_character() {
        let run = |escape: u8, input: &[u8]| {
            let mut filter = EscapeFilter::new(escape);
            let mut output = Vec::new();
            let disconnect = filter.filter(input, &mut output);
            (output, disconnect)
        };
        assert_eq!(run(b'%', b"%."), (Vec::new(), true));
        assert_eq!(run(b'%', b"~."), (b"~.".to_vec(), false));
        assert_eq!(run(b'%', b"%%x"), (b"%x".to_vec(), false));
        assert_eq!(run(1, b"\x01."), (Vec::new(), true));
    }

    #[test]
    fn an_escape_exits_255_and_a_closed_channel_exits_as_the_command_did() {
        assert_eq!(session_status(Ending::Escaped, None), EXIT_FAILURE);
        assert_eq!(session_status(Ending::Escaped, Some(0)), EXIT_FAILURE);
        assert_eq!(session_status(Ending::ChannelClosed, Some(0)), 0);
        assert_eq!(session_status(Ending::ChannelClosed, Some(42)), 42);
        assert_eq!(session_status(Ending::ChannelClosed, None), EXIT_FAILURE);
    }

    #[test]
    fn a_pty_needs_a_terminal_or_force() {
        let choice = |args: &[&str], stdin_is_tty: bool| {
            let invocation = parsed(args);
            decide_tty(&invocation, &invocation.options, stdin_is_tty)
        };
        let granted = || TtyChoice {
            request: true,
            no_terminal: false,
        };
        let none = || TtyChoice {
            request: false,
            no_terminal: false,
        };
        let spoken = || TtyChoice {
            request: false,
            no_terminal: true,
        };
        assert_eq!(choice(&["-t", "h"], true), granted());
        assert_eq!(choice(&["-t", "h"], false), spoken());
        assert_eq!(choice(&["-t", "h", "cmd"], false), spoken());
        assert_eq!(choice(&["-tt", "h"], false), granted());
        assert_eq!(choice(&["-T", "-t", "h"], true), none());
        assert_eq!(choice(&["h"], true), granted());
        assert_eq!(choice(&["h"], false), none());
        assert_eq!(choice(&["h", "cmd"], true), none());
    }

    #[test]
    fn send_env_patterns_glob_against_valid_names() {
        let environment = [
            ("LC_ALL", "C"),
            ("LC_TIME", "x"),
            ("LCX", "no"),
            ("LC_BAD NAME", "no"),
            ("LC_=", "no"),
            ("GIT_PROTOCOL", "version=2"),
        ]
        .into_iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)));
        let patterns = ["LC_*".to_string(), "GIT_PROTOCOL".to_string()];
        let found = selected_env(&patterns, environment);
        let names: Vec<&str> = found.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["LC_ALL", "LC_TIME", "GIT_PROTOCOL"]);
        assert_eq!(found[2].1, b"version=2");
        // A value need not be text.
        let raw = vec![(OsString::from("A"), OsString::from_vec(vec![0xff]))];
        assert_eq!(
            selected_env(&["A".to_string()], raw.into_iter()),
            [("A".to_string(), vec![0xff])]
        );
    }

    #[test]
    fn signed_data_is_rfc4252_shaped() {
        let data =
            signed_auth_data_in(&UNLIMITED, &[1; 32], "u", HOST_KEY_ALGORITHM, b"KEY").unwrap();
        let mut reader = Reader::new(&data);
        assert_eq!(reader.string().unwrap(), [1u8; 32]);
        assert_eq!(reader.u8().unwrap(), msg::USERAUTH_REQUEST);
        assert_eq!(reader.str().unwrap(), "u");
        assert_eq!(reader.str().unwrap(), "ssh-connection");
        assert_eq!(reader.str().unwrap(), "publickey");
        assert!(reader.bool().unwrap());
        assert_eq!(reader.str().unwrap(), "ssh-ed25519");
        assert_eq!(reader.string().unwrap(), b"KEY");
        assert!(reader.finish().is_ok());
    }

    /// What establishing a connection reads under.
    struct SetupLimits {
        clock: SetupClock,
        auth_read: Option<Duration>,
    }

    fn establish<'a>(
        stream: TcpStream,
        env: ClientEnv<'a>,
        algorithms: Vec<&'static str>,
        login: &Login<'_>,
        host_algorithms: &[&'static str],
        limits: SetupLimits,
    ) -> Result<Established<'a>> {
        let server = Greeted::by(stream, limits.clock)?;
        log_in(
            server,
            env,
            algorithms,
            login,
            host_algorithms,
            limits.auth_read,
        )
    }

    fn check_for(strict: Strict, user_files: Vec<PathBuf>) -> HostCheck {
        HostCheck {
            name: "h".into(),
            display_host: "h".into(),
            address: "127.0.0.1".into(),
            files: Arc::new(KnownHostsFiles {
                user: user_files,
                global: Vec::new(),
            }),
            strict,
            hash: false,
            batch: true,
            logger: quiet(),
            accepted: None,
            clock: SetupClock::default(),
        }
    }

    #[test]
    fn unknown_and_changed_host_keys_fail_with_the_matched_text() {
        let dir = td_fs::TempDir::new("td-ssh-known").unwrap();
        let file = dir.path().join("known_hosts");
        let blob = kex::ed25519_public_blob(&[1; 32]);
        let other = kex::ed25519_public_blob(&[2; 32]);
        let mut strict = check_for(Strict::Yes, vec![file.clone()]);
        assert!(strict
            .check(&blob)
            .err()
            .unwrap()
            .to_string()
            .contains("Host key verification failed."));
        // BatchMode cannot answer the question.
        let mut ask = check_for(Strict::Ask, vec![file.clone()]);
        assert!(ask.check(&blob).is_err());
        // accept-new records, then the same key passes and another fails.
        let mut accept = check_for(Strict::AcceptNew, vec![file.clone()]);
        accept.check(&blob).unwrap();
        accept.record_accepted();
        strict.check(&blob).unwrap();
        for mode in [Strict::Yes, Strict::AcceptNew, Strict::No, Strict::Ask] {
            let mut check = check_for(mode, vec![file.clone()]);
            assert!(check.check(&other).is_err(), "{mode:?}");
        }
    }

    #[test]
    fn a_rekey_must_present_the_same_host_key() {
        let key = PrivateKeyFile::parse(&UNLIMITED, include_str!("../tests/fixtures/mldsa87-p384"))
            .unwrap();
        let blob = key.public().blob_in(&UNLIMITED).unwrap();
        {
            let mut env = client_env();
            let zero = td_alloc::Alloc::new(0);
            let one = td_alloc::Alloc::new(1);
            env.admission = &zero;
            assert!(
                matches!(env.check_host_key(&blob), Err(Error::Io(e)) if e.kind() == io::ErrorKind::OutOfMemory)
            );
            assert!(env.pinned.is_none() && env.check.accepted.is_none());
            env.admission = &one;
            env.check_host_key(&blob).unwrap();
            env.check_host_key(&blob).unwrap();
            let other = kex::ed25519_public_blob(&[2; 32]);
            assert!(env.check_host_key(&other).is_err());
        }
    }

    #[test]
    fn a_host_key_of_small_order_is_refused_in_every_mode_and_never_recorded() {
        let dir = td_fs::TempDir::new("td-ssh-known").unwrap();
        let file = dir.path().join("known_hosts");
        let mut identity = [0u8; 32];
        identity[0] = 1;
        let blob = kex::ed25519_public_blob(&identity);
        // A pin on it pins nothing: the same blob is refused all the same.
        fs::write(&file, format!("h ssh-ed25519 {}\n", base64(&blob))).unwrap();
        for mode in [Strict::Yes, Strict::AcceptNew, Strict::No, Strict::Ask] {
            let mut check = check_for(mode, vec![file.clone()]);
            let error = check.check(&blob).err().unwrap();
            assert!(matches!(error, Error::Protocol(_)), "{mode:?}: {error}");
            assert!(check.accepted.is_none(), "{mode:?}");
        }
    }

    #[test]
    fn a_composite_pin_controls_default_host_key_preference() {
        let dir = td_fs::TempDir::new("td-ssh-host-order").unwrap();
        let path = dir.path().join("known_hosts");
        let check = check_for(Strict::Yes, vec![path.clone()]);
        let key = PrivateKeyFile::parse(&UNLIMITED, include_str!("../tests/fixtures/mldsa87-p384"))
            .unwrap();
        let line = known_hosts::new_line(
            "h",
            key.public().algorithm(),
            &base64(&key.public().blob_in(&UNLIMITED).unwrap()),
            Some(&[7; 20]),
        );
        fs::write(&path, &line).unwrap();
        assert!(known_hosts::has_pin(
            line.as_bytes(),
            "h",
            crate::signature::HYBRID
        ));
        assert_eq!(
            check
                .preferred_host_algorithms(
                    &mut [""; crate::signature::AVAILABLE.len()],
                    crate::signature::ALGORITHMS
                )
                .unwrap(),
            [crate::signature::HYBRID, HOST_KEY_ALGORITHM]
        );
        assert_eq!(
            check
                .preferred_host_algorithms(
                    &mut [""; crate::signature::AVAILABLE.len()],
                    crate::signature::AVAILABLE
                )
                .unwrap(),
            [
                crate::signature::HYBRID,
                HOST_KEY_ALGORITHM,
                crate::signature::ED448
            ]
        );
        let ed = include_str!("../tests/fixtures/mldsa87-ed448-rfc10073")
            .lines()
            .next()
            .unwrap();
        let mut blob = Writer::new();
        blob.str(crate::signature::ED448)
            .string(&from_base64(ed).unwrap());
        fs::write(
            &path,
            known_hosts::new_line("h", crate::signature::ED448, &base64(blob.as_slice()), None),
        )
        .unwrap();
        assert_eq!(
            check
                .preferred_host_algorithms(
                    &mut [""; crate::signature::AVAILABLE.len()],
                    crate::signature::AVAILABLE
                )
                .unwrap(),
            [
                crate::signature::ED448,
                HOST_KEY_ALGORITHM,
                crate::signature::HYBRID
            ]
        );
        assert_eq!(
            check
                .preferred_host_algorithms(
                    &mut [""; crate::signature::AVAILABLE.len()],
                    crate::signature::ALGORITHMS
                )
                .unwrap(),
            crate::signature::ALGORITHMS
        );
        fs::write(&path, format!("@revoked {line}")).unwrap();
        assert_eq!(
            check
                .preferred_host_algorithms(
                    &mut [""; crate::signature::AVAILABLE.len()],
                    crate::signature::ALGORITHMS
                )
                .unwrap(),
            crate::signature::ALGORITHMS
        );
    }

    #[test]
    fn an_unreadable_known_hosts_file_fails_the_connection() {
        let dir = td_fs::TempDir::new("td-ssh-known").unwrap();
        // A directory reads as an error on any account, root's included.
        let mut check = check_for(Strict::No, vec![dir.path().to_path_buf()]);
        let blob = kex::ed25519_public_blob(&[1; 32]);
        let error = check.check(&blob).err().unwrap().to_string();
        assert!(error.contains("Cannot read known hosts file"), "{error}");
        assert!(check.accepted.is_none());
        // Absent is empty, and an absent global file does not change that.
        let absent = dir.path().join("absent");
        let mut check = check_for(Strict::No, vec![absent.clone()]);
        check.files = Arc::new(KnownHostsFiles {
            user: vec![dir.path().join("absent")],
            global: vec![dir.path().join("absent2")],
        });
        check.check(&blob).unwrap();
        check.record_accepted();
        assert!(fs::read_to_string(&absent).unwrap().contains("ssh-ed25519"));
    }

    #[test]
    fn a_pin_survives_a_line_that_is_not_utf8() {
        let dir = td_fs::TempDir::new("td-ssh-known").unwrap();
        let file = dir.path().join("known_hosts");
        let blob = kex::ed25519_public_blob(&[1; 32]);
        let other = kex::ed25519_public_blob(&[2; 32]);
        let mut bytes = b"\xff\xfe\n".to_vec();
        bytes.extend_from_slice(format!("h ssh-ed25519 {}\n", base64(&blob)).as_bytes());
        fs::write(&file, bytes).unwrap();
        let mut check = check_for(Strict::No, vec![file.clone()]);
        check.check(&blob).unwrap();
        assert!(check.check(&other).is_err());
    }

    #[test]
    fn path_lists_reserve_before_expanding_names() {
        let calls = std::cell::Cell::new(0);
        let expand = |name: &str| {
            calls.set(calls.get() + 1);
            Ok(PathBuf::from(name))
        };
        let explicit = vec!["one".into(), "none".into(), "two".into()];
        let options = Options::default();
        for files in [Some(&explicit), None] {
            let defaults = ["one", "two"];
            let before = calls.get();
            let refused = known_hosts_files(&td_alloc::Alloc::new(0), files, &defaults, expand);
            assert!(matches!(refused, Err(Error::Io(e)) if e.kind() == io::ErrorKind::OutOfMemory));
            assert_eq!(calls.get(), before);
            for ad in [&td_alloc::Alloc::new(1), &UNLIMITED] {
                assert_eq!(
                    known_hosts_files(ad, files, &defaults, expand).unwrap(),
                    [Path::new("one"), Path::new("two")]
                );
            }
        }
        for args in [explicit.as_slice(), &[]] {
            let before = calls.get();
            assert!(identity_paths(&td_alloc::Alloc::new(0), args, &options, expand).is_err());
            assert_eq!(calls.get(), before);
            let paths = identity_paths(&td_alloc::Alloc::new(1), args, &options, expand).unwrap();
            if args.is_empty() {
                assert_eq!(
                    paths,
                    [
                        Path::new("~/.ssh/id_ed25519"),
                        Path::new("~/.ssh/id_mldsa87_p384")
                    ]
                );
            } else {
                assert_eq!(paths, [Path::new("one"), Path::new("two")]);
            }
        }
    }

    #[test]
    fn none_means_no_file_and_dev_null_stays_a_file() {
        let default = ["/default"];
        let files = |configured: Option<Vec<String>>| {
            known_hosts_files(&UNLIMITED, configured.as_ref(), &default, |value| {
                Ok(PathBuf::from(value))
            })
            .unwrap()
        };
        assert!(files(Some(vec!["none".to_string()])).is_empty());
        assert!(files(Some(vec!["NONE".to_string()])).is_empty());
        assert_eq!(
            files(Some(vec!["/dev/null".to_string()])),
            [PathBuf::from("/dev/null")]
        );
        assert_eq!(files(None), [PathBuf::from("/default")]);

        // With no file, a new host is accepted and written nowhere.
        let blob = kex::ed25519_public_blob(&[1; 32]);
        let mut check = check_for(Strict::No, Vec::new());
        check.check(&blob).unwrap();
        check.record_accepted();
        assert!(check.accepted.is_none());
        // /dev/null keeps reading empty and swallowing what is recorded.
        let mut check = check_for(Strict::No, vec![PathBuf::from("/dev/null")]);
        check.check(&blob).unwrap();
        check.record_accepted();
    }

    #[test]
    fn a_new_entry_starts_its_own_line() {
        let dir = td_fs::TempDir::new("td-ssh-known").unwrap();
        let file = dir.path().join("known_hosts");
        fs::write(&file, "other ssh-ed25519 KEY").unwrap();
        append_known_host(&file, "h ssh-ed25519 NEW\n").unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "other ssh-ed25519 KEY\nh ssh-ed25519 NEW\n"
        );
        append_known_host(&file, "i ssh-ed25519 NEWER\n").unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "other ssh-ed25519 KEY\nh ssh-ed25519 NEW\ni ssh-ed25519 NEWER\n"
        );
    }

    #[test]
    fn simultaneous_td_writers_record_both_hosts() {
        let dir = td_fs::TempDir::new("concurrent-hosts").unwrap();
        let path = dir.path().join("known_hosts");
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for pin in ["first key\n", "second key\n"] {
                scope.spawn(|| {
                    start.wait();
                    append_known_host(&path, pin).unwrap();
                });
            }
        });
        let lines = fs::read_to_string(path).unwrap();
        assert!(matches!(
            lines.as_str(),
            "first key\nsecond key\n" | "second key\nfirst key\n"
        ));
    }

    #[test]
    fn short_host_append_preserves_complete_lines_and_independent_appends() {
        let dir = td_fs::TempDir::new("td-host-short").unwrap();
        let path = dir.path().join("hosts");
        fs::write(&path, b"old pin").unwrap();
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .unwrap();
        let writer = OpenOptions::new().write(true).open(&path).unwrap();
        let mut first = true;
        let result = append_record(&mut file, &writer, b"new pin\n", |file, bytes| {
            if std::mem::take(&mut first) {
                file.write(&bytes[..3])
            } else {
                OpenOptions::new()
                    .append(true)
                    .open(&path)?
                    .write_all(b"other pin\n")?;
                Err(io::Error::from_raw_os_error(28))
            }
        });
        assert_eq!(result.unwrap_err().raw_os_error(), Some(28));
        assert_eq!(fs::read(&path).unwrap(), b"old pin\n\n\nother pin\n");
        append_known_host(&path, "new pin\n").unwrap();
        assert!(fs::read(&path).unwrap().ends_with(b"other pin\nnew pin\n"));
    }

    #[test]
    fn pins_only_in_other_key_types_warn_and_the_host_counts_as_unknown() {
        let dir = td_fs::TempDir::new("td-ssh-known").unwrap();
        let file = dir.path().join("known_hosts");
        let rsa = base64(b"rsa blob");
        fs::write(&file, format!("h ssh-rsa {rsa}\n")).unwrap();
        let blob = kex::ed25519_public_blob(&[1; 32]);
        let mut check = check_for(Strict::Yes, vec![file.clone()]);
        let (verdict, warnings) = check
            .read_files(HOST_KEY_ALGORITHM, &base64(&blob))
            .unwrap();
        assert_eq!(verdict, Verdict::Unknown);
        assert_eq!(warnings.len(), 1);
        assert_eq!(
            warnings[0],
            format!(
                "WARNING: ssh-rsa key found for host h\nin {}:1\nssh-rsa key fingerprint {}.",
                file.display(),
                fingerprint_of_blob(b"rsa blob")
            )
        );
        // Strict refuses; accept-new takes the Ed25519 key beside the other pin.
        assert!(check.check(&blob).is_err());
        let mut accept = check_for(Strict::AcceptNew, vec![file.clone()]);
        accept.check(&blob).unwrap();
        accept.record_accepted();
        check.check(&blob).unwrap();
    }

    #[test]
    fn the_host_key_question_is_bounded_for_every_source() {
        let mut asked = 0;
        let result = confirm_host_key(
            || {
                asked += 1;
                Ok("nonsense".to_string())
            },
            "SHA256:fp",
            &quiet(),
        );
        assert!(result.is_err());
        assert_eq!(asked, HOST_KEY_TRIES);
        // A prompt that cannot answer, as at a hung-up terminal, stops at once.
        let mut asked = 0;
        let result = confirm_host_key(
            || {
                asked += 1;
                Err(Error::refused("read_passphrase: end of input"))
            },
            "SHA256:fp",
            &quiet(),
        );
        assert!(result.is_err());
        assert_eq!(asked, 1);
        for answer in ["yes", "SHA256:fp"] {
            confirm_host_key(|| Ok(answer.to_string()), "SHA256:fp", &quiet()).unwrap();
        }
        assert!(confirm_host_key(|| Ok("no".to_string()), "SHA256:fp", &quiet()).is_err());
    }

    #[test]
    fn refused_decryption_never_repeats_the_passphrase_prompt() {
        let identity = Identity {
            path: Path::new("/key"),
            file: PrivateKeyFile::parse(
                &UNLIMITED,
                include_str!("../tests/fixtures/protected_ed25519"),
            )
            .unwrap(),
        };
        let mut refused_after_prompt = false;
        let mut accepted = false;
        for limit in 0..=12 {
            let mut asked = 0;
            let result = decrypt_identity(&td_alloc::Alloc::new(limit), &identity, 3, |_| {
                asked += 1;
                Ok(b"hunter2".to_vec())
            });
            assert!(asked <= 1);
            match result {
                Err(Error::Io(e)) if e.kind() == io::ErrorKind::OutOfMemory => {
                    refused_after_prompt |= asked == 1;
                }
                Ok(key) => {
                    assert_eq!(key.public().comment, "td-ssh fixture");
                    accepted = true;
                    break;
                }
                _ => panic!("unexpected decryption outcome"),
            }
        }
        assert!(refused_after_prompt && accepted);
    }

    #[test]
    fn identities_must_be_the_callers_and_private() {
        let path = Path::new("/k");
        assert_eq!(identity_problem(1000, 0o600, 1000, path), None);
        assert_eq!(identity_problem(1000, 0o400, 1000, path), None);
        let too_open = identity_problem(1000, 0o640, 1000, path).unwrap();
        assert!(too_open.contains("too open"), "{too_open}");
        let not_mine = identity_problem(1001, 0o600, 1000, path).unwrap();
        assert!(not_mine.contains("Bad owner"), "{not_mine}");
        // Root's key is no exception for anyone else.
        assert!(identity_problem(0, 0o600, 1000, path).is_some());
    }

    #[test]
    fn a_key_file_loads_only_when_private() {
        let dir = td_fs::TempDir::new("td-ssh-identity").unwrap();
        let path = dir.path().join("k");
        let text = PrivateKey::from_seed_in(&UNLIMITED, &[3; 32], "")
            .unwrap()
            .to_file_in(&UNLIMITED, 1)
            .unwrap();
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_identity(&UNLIMITED, &path, &quiet())
            .unwrap()
            .is_none());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            matches!(load_identity(&td_alloc::Alloc::new(0), &path, &quiet()),
            Err(Error::Io(e)) if e.kind() == io::ErrorKind::OutOfMemory)
        );
        assert!(load_identity(&UNLIMITED, &path, &quiet())
            .unwrap()
            .is_some());
    }

    #[test]
    fn dash_f_none_reads_nothing_and_the_default_user_file_is_checked() {
        let dir = td_fs::TempDir::new("td-ssh-config").unwrap();
        let home = dir.path();
        let mut options = Options::default();
        read_configuration(&UNLIMITED, &mut options, Some(Path::new("none")), "h", home).unwrap();
        assert!(read_configuration(
            &UNLIMITED,
            &mut options,
            Some(Path::new("absent")),
            "h",
            home
        )
        .is_err());
        let config = dir.path().join(".ssh/config");
        fs::create_dir(dir.path().join(".ssh")).unwrap();
        fs::write(&config, "Port 7\n").unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o666)).unwrap();
        // `-F none` leaves the same file unread.
        read_configuration(&UNLIMITED, &mut options, Some(Path::new("none")), "h", home).unwrap();
        assert_eq!(options.port, None);
        let error = read_configuration(&UNLIMITED, &mut options, None, "h", home)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("Bad owner or permissions on"), "{error}");
        // The same file named by `-F` is the caller's own choice.
        read_configuration(&UNLIMITED, &mut options, Some(&config), "h", home).unwrap();
        assert_eq!(options.port, Some(7));
    }

    #[test]
    fn a_read_limit_covers_setup_and_a_write_limit_covers_keepalive() {
        let options = |args: &[&str]| {
            let mut options = Options::default();
            for arg in args {
                options.apply_option(&UNLIMITED, arg).unwrap();
            }
            options
        };
        assert_eq!(setup_read_limit(&options(&[])), None);
        assert_eq!(
            setup_read_limit(&options(&["ConnectTimeout=7", "ServerAliveInterval=2"])),
            Some(Duration::from_secs(7))
        );
        let alive = options(&["ServerAliveInterval=2", "ServerAliveCountMax=5"]);
        assert_eq!(setup_read_limit(&alive), Some(Duration::from_secs(10)));
        assert_eq!(keepalive_limit(&alive), Some(Duration::from_secs(10)));
        // The default count, and a count of none still bounding one interval.
        let alive = options(&["ServerAliveInterval=2"]);
        assert_eq!(keepalive_limit(&alive), Some(Duration::from_secs(6)));
        let alive = options(&["ServerAliveInterval=2", "ServerAliveCountMax=0"]);
        assert_eq!(keepalive_limit(&alive), Some(Duration::from_secs(2)));
        assert_eq!(keepalive_limit(&options(&["ServerAliveInterval=0"])), None);
        assert_eq!(keepalive_limit(&options(&["ConnectTimeout=3"])), None);
    }

    #[test]
    fn a_stalled_write_fails_as_a_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stream = TcpStream::connect(address).unwrap();
        // Accepted and never read.
        let _peer = listener.accept().unwrap();
        let mut options = Options::default();
        options
            .apply_option(&UNLIMITED, "ServerAliveInterval=1")
            .unwrap();
        options
            .apply_option(&UNLIMITED, "ServerAliveCountMax=1")
            .unwrap();
        apply_socket_limits(&stream, &options).unwrap();
        let mut writer = PacketWriter::new(stream);
        let piece = vec![0u8; 32 * 1024];
        let error = within_limit(move || loop {
            if let Err(error) = writer.write_packet(&piece) {
                break error;
            }
        });
        assert!(is_timeout(&error), "{error}");
        assert_eq!(
            timeout_message("u@h"),
            "Timeout, server u@h not responding."
        );
    }

    /// A shared sink, so a test can read what was written behind a `Conn`.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Shared {
        /// The unencrypted packets written so far.
        fn messages(&self) -> Vec<Vec<u8>> {
            let bytes = self.0.lock().unwrap().clone();
            let mut reader = PacketReader::new(io::Cursor::new(bytes));
            std::iter::from_fn(|| reader.read_packet().ok()).collect()
        }
    }

    fn client_env() -> ClientEnv<'static> {
        ClientEnv {
            admission: &UNLIMITED,
            random: RandomSource(File::open("/dev/urandom").unwrap()),
            check: check_for(Strict::No, Vec::new()),
            pinned: None,
            first: None,
        }
    }

    fn test_conn() -> (Conn<Shared, ClientEnv<'static>>, Shared) {
        let shared = Shared::default();
        // The reader side is never reached: these tests run no key exchange.
        let (rx_keys, receiver) = mpsc::sync_channel(1);
        std::mem::forget(receiver);
        let kex = Kex::new(Role::Client, "SSH-2.0-a", "SSH-2.0-b", DEFAULT_KEX.to_vec());
        let conn = Conn::new(
            PacketWriter::new(shared.clone()),
            rx_keys,
            kex,
            client_env(),
            conn::event_channel().0.flow().clone(),
        );
        (conn, shared)
    }

    fn test_session() -> Session {
        Session {
            peer_channel: None,
            credit: None,
            window: LocalWindow::default(),
            stdout: None,
            stderr: None,
            handles: Vec::new(),
            exit_code: None,
            want_tty: false,
            stdin_is_tty: false,
            guard: None,
            modes: None,
            max_packet: CHANNEL_MAX_PACKET,
            start_stdin: None,
            stdin_null: false,
            command: Some(b"cat".to_vec()),
            env: Vec::new(),
            term: "dumb".to_string(),
            size: sys::Winsize::default(),
            pending: VecDeque::new(),
            stdout_broken: false,
            logger: quiet(),
        }
    }

    fn confirmation(peer: u32) -> Vec<u8> {
        let mut message = Writer::message(msg::CHANNEL_OPEN_CONFIRMATION);
        message
            .u32(SESSION_CHANNEL)
            .u32(peer)
            .u32(1 << 20)
            .u32(1 << 15);
        message.into_vec()
    }

    #[test]
    fn stdin_null_sends_eof_right_after_the_session_starts() {
        let (mut conn, shared) = test_conn();
        let mut session = test_session();
        session.stdin_null = true;
        session.on_message(&confirmation(9), 0, &mut conn).unwrap();
        let messages = shared.messages();
        let numbers: Vec<u8> = messages.iter().map(|message| message[0]).collect();
        assert_eq!(numbers, [msg::CHANNEL_REQUEST, msg::CHANNEL_EOF]);
        let mut eof = Reader::new(&messages[1][1..]);
        assert_eq!(eof.u32().unwrap(), 9);

        // Otherwise stdin's own end signals it, and nothing is sent early.
        let (mut conn, shared) = test_conn();
        let mut session = test_session();
        session.on_message(&confirmation(9), 0, &mut conn).unwrap();
        let numbers: Vec<u8> = shared.messages().iter().map(|m| m[0]).collect();
        assert_eq!(numbers, [msg::CHANNEL_REQUEST]);
    }

    #[test]
    fn a_remote_command_and_send_env_values_go_out_as_bytes() {
        let (mut conn, shared) = test_conn();
        let mut session = test_session();
        session.command = Some(b"printf \xff".to_vec());
        session.env = vec![("A".to_string(), vec![0xfe])];
        session.on_message(&confirmation(9), 0, &mut conn).unwrap();
        let messages = shared.messages();
        let mut env = Reader::new(&messages[0][1..]);
        env.u32().unwrap();
        assert_eq!(env.str().unwrap(), "env");
        env.bool().unwrap();
        assert_eq!(env.str().unwrap(), "A");
        assert_eq!(env.string().unwrap(), [0xfe]);
        let mut exec = Reader::new(&messages[1][1..]);
        exec.u32().unwrap();
        assert_eq!(exec.str().unwrap(), "exec");
        exec.bool().unwrap();
        assert_eq!(exec.string().unwrap(), b"printf \xff");
    }

    fn channel_data(number: u8, kind: Option<u32>, data: &[u8]) -> Vec<u8> {
        let mut message = Writer::message(number);
        message.u32(SESSION_CHANNEL);
        if let Some(kind) = kind {
            message.u32(kind);
        }
        message.string(data);
        message.into_vec()
    }

    #[test]
    fn data_with_nowhere_to_go_is_credited_back() {
        let piece = vec![0u8; CHANNEL_MAX_PACKET as usize];
        for (number, kind) in [
            // Data after CHANNEL_EOF, which has dropped both sinks.
            (msg::CHANNEL_DATA, None),
            (msg::CHANNEL_EXTENDED_DATA, Some(msg::EXTENDED_DATA_STDERR)),
            // An extended type td-ssh has no stream for.
            (msg::CHANNEL_EXTENDED_DATA, Some(77)),
        ] {
            let (mut conn, shared) = test_conn();
            let mut session = test_session();
            session.peer_channel = Some(9);
            // Three windows' worth: without credit the first would be the last.
            let total = 3 * CHANNEL_WINDOW as usize;
            for _ in 0..total / piece.len() {
                session
                    .on_message(&channel_data(number, kind, &piece), 0, &mut conn)
                    .unwrap();
            }
            let granted: u64 = shared
                .messages()
                .iter()
                .filter(|message| message[0] == msg::CHANNEL_WINDOW_ADJUST)
                .map(|message| {
                    let mut reader = Reader::new(&message[1..]);
                    assert_eq!(reader.u32().unwrap(), 9);
                    u64::from(reader.u32().unwrap())
                })
                .sum();
            assert!(granted >= 2 * u64::from(CHANNEL_WINDOW), "{granted}");
        }
    }

    #[test]
    fn stderr_data_of_an_unknown_type_never_reaches_stderr() {
        let (mut conn, _shared) = test_conn();
        let mut session = test_session();
        #[derive(Clone, Default)]
        struct Shared(Arc<Mutex<Vec<u8>>>);
        impl Write for Shared {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let drained = Shared::default();
        let (events, _receiver) = conn::event_channel();
        let (sink, handle) = conn::spawn_sink(drained.clone(), 2, WhenBroken::Discard, events);
        session.stderr = Some(sink);
        session
            .on_message(
                &channel_data(msg::CHANNEL_EXTENDED_DATA, Some(77), b"x"),
                0,
                &mut conn,
            )
            .unwrap();
        session
            .on_message(
                &channel_data(
                    msg::CHANNEL_EXTENDED_DATA,
                    Some(msg::EXTENDED_DATA_STDERR),
                    b"y",
                ),
                0,
                &mut conn,
            )
            .unwrap();
        session.stderr = None;
        handle.unwrap().join().unwrap();
        assert_eq!(*drained.0.lock().unwrap(), b"y");
    }

    #[test]
    fn peer_text_in_a_session_message_is_filtered() {
        let (mut conn, _) = test_conn();
        let mut session = test_session();
        let mut failure = Writer::message(msg::CHANNEL_OPEN_FAILURE);
        failure.u32(0).u32(1).str("no\x1b]0;PWNED\x07").str("");
        let text = session
            .on_message(failure.as_slice(), 0, &mut conn)
            .err()
            .unwrap()
            .to_string();
        assert_eq!(text, "channel open failed: no?]0;PWNED?");
    }

    /// A sink's far end that holds every write until released: a stalled consumer.
    struct Stalled {
        release: mpsc::Receiver<()>,
        seen: Arc<Mutex<usize>>,
    }

    impl Write for Stalled {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let _ = self.release.recv();
            *self.seen.lock().unwrap() += data.len();
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Runs `work` where a hang is a test failure, not a stuck test run.
    fn within_limit<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (done, finished) = mpsc::channel();
        thread::spawn(move || {
            let _ = done.send(work());
        });
        finished.recv_timeout(LIMIT).expect("it hung")
    }

    /// Past the queue by enough writes that one is still to send its credit.
    const QUEUED: usize = conn::EVENT_QUEUE + 16;
    const PIECE: usize = conn::CHANNEL_MAX_PACKET as usize;

    fn no_escape() -> EscapeWait<'static> {
        static NEVER: AtomicBool = AtomicBool::new(false);
        EscapeWait {
            escaped: &NEVER,
            patience: Duration::ZERO,
        }
    }

    /// Keys a test types, a chunk a read, each read counted as it is taken.
    struct Typed {
        keys: mpsc::Receiver<Vec<u8>>,
        reads: Arc<AtomicUsize>,
    }

    impl Read for Typed {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let Ok(chunk) = self.keys.recv() else {
                return Ok(0);
            };
            self.reads.fetch_add(1, Ordering::SeqCst);
            buffer[..chunk.len()].copy_from_slice(&chunk);
            Ok(chunk.len())
        }
    }

    /// A session's stdin as the client wires it: the reading thread, the source
    /// behind it, and the queue they both send to.
    struct Typing {
        keys: mpsc::Sender<Vec<u8>>,
        reads: Arc<AtomicUsize>,
        order: Arc<SourceOrder>,
        credit: Arc<Credit>,
        events: conn::EventSender,
        receiver: EventReceiver,
        _listener: TcpListener,
    }

    fn typing(window: u32) -> Typing {
        let (events, receiver) = conn::event_channel();
        let credit = Credit::new(window, events.flow().clone());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let control = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let exit = EscapeExit {
            events: events.clone(),
            escaped: Arc::new(AtomicBool::new(false)),
            control,
            cooked: sys::Termios::default(),
        };
        let (keys, typed) = mpsc::channel();
        let reads = Arc::new(AtomicUsize::new(0));
        let max_packet = CHANNEL_MAX_PACKET as usize;
        let direct = Direct {
            credit: credit.clone(),
            max_packet,
        };
        let input = EscapingStdin::spawn(
            Typed {
                keys: typed,
                reads: reads.clone(),
            },
            EscapeFilter::new(DEFAULT_ESCAPE),
            exit,
            direct,
        );
        let order = input.order.clone();
        conn::spawn_source(
            input,
            SESSION_CHANNEL,
            false,
            max_packet,
            credit.clone(),
            events.clone(),
        );
        Typing {
            keys,
            reads,
            order,
            credit,
            events,
            receiver,
            _listener: listener,
        }
    }

    fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + LIMIT;
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            thread::yield_now();
        }
    }

    fn typed_data(receiver: &EventReceiver) -> Vec<u8> {
        match receiver.recv_timeout(LIMIT) {
            Ok(Event::Output {
                channel: SESSION_CHANNEL,
                stderr: false,
                data,
            }) => data,
            Ok(_) => panic!("not typed data"),
            Err(error) => panic!("no typed data: {error:?}"),
        }
    }

    /// Keys reach the core in the order typed, whichever way each went: past the
    /// source while the window has room, through it while the window is shut.
    #[test]
    fn keys_keep_their_order_past_the_source_and_through_it() {
        let t = typing(16);
        let mut typed = Vec::new();
        for i in 0..2000 {
            let key = format!("{i},").into_bytes();
            typed.extend_from_slice(&key);
            t.keys.send(key).unwrap();
        }
        let mut seen = Vec::new();
        while seen.len() < typed.len() {
            let data = typed_data(&t.receiver);
            // The peer's grant for what arrived, as a window adjust gives it.
            t.credit.add(u32::try_from(data.len()).unwrap());
            seen.extend_from_slice(&data);
        }
        assert_eq!(seen, typed);
    }

    /// A key the window has room for does not wait on a core whose queue is over
    /// its budget, as one blocked in a write leaves it: the reading thread goes
    /// on reading, the key goes through the source, and its credit is taken once.
    #[test]
    fn keys_wait_on_no_full_queue_and_are_charged_once() {
        let window = 1 << 20;
        let t = typing(window);
        t.keys.send(b"a".to_vec()).unwrap();
        assert_eq!(typed_data(&t.receiver), b"a");
        until("the source never went idle", || {
            t.order.idle.load(Ordering::SeqCst) && t.order.queued.load(Ordering::SeqCst) == 0
        });
        // Over the budget for every source until the core takes it.
        let stuffed = Event::Output {
            channel: SESSION_CHANNEL + 1,
            stderr: false,
            data: vec![0; conn::EVENT_BUDGET + 1],
        };
        t.events.send(stuffed).unwrap();
        for key in [b"b", b"c", b"d"] {
            t.keys.send(key.to_vec()).unwrap();
        }
        until("a key waited on the core", || {
            t.reads.load(Ordering::SeqCst) == 4
        });
        assert!(matches!(
            t.receiver.recv_timeout(LIMIT),
            Ok(Event::Output { channel, .. }) if channel == SESSION_CHANNEL + 1
        ));
        let mut seen = Vec::new();
        while seen.len() < 3 {
            seen.extend_from_slice(&typed_data(&t.receiver));
        }
        assert_eq!(seen, b"bcd");
        assert!(
            t.credit.take_now(window as usize - 4),
            "credit charged twice"
        );
        assert!(!t.credit.take_now(1), "credit not charged");
    }

    struct StalledSink {
        events: conn::EventSender,
        receiver: EventReceiver,
        handle: JoinHandle<()>,
        release: mpsc::Sender<()>,
        seen: Arc<Mutex<usize>>,
    }

    /// More credits than the event queue holds waiting to be read, behind a stalled
    /// consumer that `release` lets go, and the sink already dropped. Data sent to a
    /// sink is one buffer and credit is reported a packet's worth at a time, so
    /// filling the queue takes one packet-sized write per credit.
    fn stalled_sink() -> StalledSink {
        let (events, receiver) = conn::event_channel();
        let (release, gate) = mpsc::channel();
        let seen = Arc::new(Mutex::new(0));
        let writer = Stalled {
            release: gate,
            seen: seen.clone(),
        };
        let (sink, handle) =
            conn::spawn_sink(writer, SESSION_CHANNEL, WhenBroken::Discard, events.clone());
        let piece = vec![1u8; PIECE];
        for written in 1..=conn::EVENT_QUEUE {
            assert!(sink.send(&piece));
            release.send(()).unwrap();
            let deadline = Instant::now() + LIMIT;
            while *seen.lock().unwrap() < written * PIECE {
                assert!(Instant::now() < deadline, "the consumer never wrote");
                thread::yield_now();
            }
        }
        for _ in conn::EVENT_QUEUE..QUEUED {
            assert!(sink.send(&piece));
        }
        StalledSink {
            events,
            receiver,
            handle: handle.unwrap(),
            release,
            seen,
        }
    }

    #[test]
    fn closing_with_more_output_than_the_queue_holds_finishes_and_loses_nothing() {
        let sink = stalled_sink();
        drop(sink.events);
        for _ in 0..QUEUED {
            sink.release.send(()).unwrap();
        }
        let (handle, receiver) = (sink.handle, sink.receiver);
        within_limit(move || {
            drain_while_joining(vec![handle], &receiver, &no_escape(), &mut |_| {});
        });
        assert_eq!(*sink.seen.lock().unwrap(), QUEUED * PIECE);
    }

    #[test]
    fn the_terminal_is_restored_before_a_stalled_consumer_is_waited_for() {
        let sink = stalled_sink();
        drop(sink.events);
        let (handle, receiver, release) = (sink.handle, sink.receiver, sink.release);
        // Only restoring lets the consumer proceed: waiting first would hang.
        within_limit(move || {
            finish_output(
                || {
                    for _ in 0..QUEUED {
                        release.send(()).unwrap();
                    }
                },
                vec![handle],
                &receiver,
                &no_escape(),
                &mut |_| {},
            )
        });
        assert_eq!(*sink.seen.lock().unwrap(), QUEUED * PIECE);
    }

    #[test]
    fn a_peer_still_sending_cannot_keep_the_drain_open() {
        let sink = stalled_sink();
        for _ in 0..QUEUED {
            sink.release.send(()).unwrap();
        }
        // The reader thread with a server sending IGNORE for ever.
        let events = sink.events;
        let flood = thread::spawn(move || {
            while events
                .send(Event::Packet {
                    payload: vec![msg::IGNORE],
                    seq: 0,
                })
                .is_ok()
            {}
        });
        let (handle, receiver) = (sink.handle, sink.receiver);
        within_limit(move || {
            drain_while_joining(vec![handle], &receiver, &no_escape(), &mut |_| {});
            // What ends such a reader.
            drop(receiver);
        });
        assert_eq!(*sink.seen.lock().unwrap(), QUEUED * PIECE);
        flood.join().unwrap();
    }

    /// The server's half of a key exchange, for tests of what the client does.
    struct ServerEnv {
        signing: ed25519::SigningKey,
    }

    impl ServerEnv {
        fn new() -> Self {
            Self {
                signing: ed25519::SigningKey::from_seed(&[42; 32]).unwrap(),
            }
        }
    }

    impl KexEnvironment for ServerEnv {
        fn admission(&self) -> &td_alloc::Alloc {
            &UNLIMITED
        }
        fn random(&mut self, out: &mut [u8]) -> Result<()> {
            File::open("/dev/urandom")?.read_exact(out)?;
            Ok(())
        }
        fn host_key_blob(&mut self) -> Result<Vec<u8>> {
            Ok(kex::ed25519_public_blob(&self.signing.public_key()))
        }
        fn sign(
            &mut self,
            hash: &crate::kex::ExchangeHash,
            _transcript: &crate::kex::Transcript<'_>,
        ) -> Result<Vec<u8>> {
            ed25519_signature_blob_in(&UNLIMITED, &self.signing.sign(hash).unwrap())
        }
        fn check_host_key(&mut self, _blob: &[u8]) -> Result<()> {
            Ok(())
        }
    }

    struct FakeServer {
        reader: PacketReader<TcpStream>,
        writer: PacketWriter<TcpStream>,
        kex: Kex,
        env: ServerEnv,
    }

    impl FakeServer {
        fn accept(listener: &TcpListener) -> Self {
            let (mut stream, _) = listener.accept().unwrap();
            let client_version = exchange_versions(&mut stream, false).unwrap();
            let mut env = ServerEnv::new();
            let mut kex = Kex::new(
                Role::Server,
                &client_version,
                IDENTIFICATION,
                DEFAULT_KEX.to_vec(),
            );
            let mut reader = PacketReader::new(stream.try_clone().unwrap());
            let mut writer = PacketWriter::new(stream);
            conn::initial_kex(&mut reader, &mut writer, &mut kex, &mut env).unwrap();
            Self {
                reader,
                writer,
                kex,
                env,
            }
        }

        fn expect(&mut self, number: u8) -> Vec<u8> {
            let payload = self.reader.read_packet().unwrap();
            assert_eq!(payload[0], number);
            payload
        }

        fn send(&mut self, payload: &[u8]) {
            self.writer.write_packet(payload).unwrap();
        }

        /// Starts a rekey, and returns once it finished, with whatever
        /// application messages the client had sent before it saw the KEXINIT.
        fn rekey(&mut self) -> Vec<Vec<u8>> {
            self.rekey_sending(&[])
        }

        /// A rekey that sends `between` right after its KEXINIT.
        fn rekey_sending(&mut self, between: &[&[u8]]) -> Vec<Vec<u8>> {
            let init = self.kex.start(&mut self.env).unwrap();
            self.send(&init);
            for payload in between {
                self.send(payload);
            }
            let mut in_flight = Vec::new();
            loop {
                let payload = self.reader.read_packet().unwrap();
                if msg::is_kex(payload[0]) {
                    let finished = conn::kex_step(
                        &mut self.reader,
                        &mut self.writer,
                        &mut self.kex,
                        &mut self.env,
                        &payload,
                    )
                    .unwrap();
                    if finished {
                        return in_flight;
                    }
                } else {
                    in_flight.push(payload);
                }
            }
        }

        /// The client's next request, whether it crossed a rekey or follows it.
        fn request_after_rekey(&mut self) -> Vec<u8> {
            let in_flight = self.rekey();
            let request = in_flight.first().cloned();
            let request = request.unwrap_or_else(|| self.expect(msg::USERAUTH_REQUEST));
            assert_eq!(request[0], msg::USERAUTH_REQUEST);
            request
        }
    }

    /// A consumer that never lets go cannot hold `~.` back.
    #[test]
    fn leaving_by_escape_does_not_wait_for_a_stalled_consumer() {
        let sink = stalled_sink();
        let (handle, receiver, release) = (sink.handle, sink.receiver, sink.release);
        let start = Instant::now();
        finish_output(
            || {},
            vec![handle],
            &receiver,
            &EscapeWait {
                escaped: &AtomicBool::new(true),
                patience: Duration::from_millis(100),
            },
            &mut |_| {},
        );
        assert!(start.elapsed() < LIMIT);
        drop(release);
    }

    /// The flag was once read as the drain began, and `~.` during it did nothing.
    #[test]
    fn an_escape_during_the_drain_ends_it_too() {
        let sink = stalled_sink();
        let (handle, receiver, release) = (sink.handle, sink.receiver, sink.release);
        let escaped = Arc::new(AtomicBool::new(false));
        let pressing = escaped.clone();
        let press = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            pressing.store(true, Ordering::SeqCst);
        });
        let during = escaped.clone();
        let hold = release;
        within_limit(move || {
            let wait = EscapeWait {
                escaped: &during,
                patience: Duration::from_millis(100),
            };
            drain_while_joining(vec![handle], &receiver, &wait, &mut |_| {});
        });
        assert!(escaped.load(Ordering::SeqCst), "ended before the escape");
        press.join().unwrap();
        drop(hold);
    }

    /// Status and end of connection, queued behind a write that then failed.
    #[test]
    fn the_drain_shows_what_was_queued_after_the_sinks_have_gone() {
        let (events, receiver) = conn::event_channel();
        let mut exit = channel_request(0, "exit-status", false);
        exit.u32(7);
        events
            .send(Event::Packet {
                payload: exit.into_vec(),
                seq: 0,
            })
            .unwrap();
        let mut seen = Vec::new();
        drain_while_joining(Vec::new(), &receiver, &no_escape(), &mut |event| {
            if let Event::Packet { payload, .. } = event {
                seen.push(ExitReport::in_packet(&payload));
            }
        });
        assert!(matches!(seen[..], [Some(ExitReport::Status(7))]));
    }

    #[test]
    fn only_a_complete_exit_request_is_a_report() {
        let mut signal = channel_request(0, "exit-signal", false);
        signal.str("TERM").bool(false).str("").str("");
        assert!(matches!(
            ExitReport::in_packet(signal.as_slice()),
            Some(ExitReport::Signal(name)) if name == "TERM"
        ));
        let status = channel_request(0, "exit-status", false);
        assert!(ExitReport::in_packet(status.as_slice()).is_none());
        let other = channel_request(0, "keepalive@openssh.com", true);
        assert!(ExitReport::in_packet(other.as_slice()).is_none());
        assert!(ExitReport::in_packet(&[msg::IGNORE]).is_none());
        assert!(ExitReport::in_packet(&[]).is_none());
    }

    /// A server sending the identification a byte at a time, each inside any limit
    /// on one read, is still held to the whole of `ConnectTimeout`.
    #[test]
    fn connect_timeout_is_one_deadline_however_the_bytes_are_dripped() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            for byte in b"SSH-2.0-a-very-long-version-string-sent-slowly\r\n"
                .iter()
                .cycle()
            {
                if stream.write_all(&[*byte]).is_err() {
                    return;
                }
                if stopped.recv_timeout(Duration::from_millis(100)).is_ok() {
                    return;
                }
            }
        });
        let stream = TcpStream::connect(address).unwrap();
        let mut options = Options::default();
        options
            .apply_option(&UNLIMITED, "ConnectTimeout=1")
            .unwrap();
        apply_socket_limits(&stream, &options).unwrap();
        let start = Instant::now();
        let error = within_limit(move || {
            let identities = test_identity();
            let logger = quiet();
            let login = Login {
                user: "u",
                identities: &identities,
                prompts: 3,
                batch: true,
                logger: &logger,
                terminal: None,
            };
            let limits = SetupLimits {
                clock: SetupClock::until(Some(Duration::from_secs(1))),
                auth_read: Some(Duration::from_secs(1)),
            };
            establish(
                stream,
                client_env(),
                DEFAULT_KEX.to_vec(),
                &login,
                crate::signature::ALGORITHMS,
                limits,
            )
            .err()
            .unwrap()
        });
        assert!(is_timeout(&error), "{error}");
        assert!(start.elapsed() < Duration::from_secs(4));
        drop(stop);
        server.join().unwrap();
    }

    #[test]
    fn time_at_the_host_key_question_does_not_count_against_the_deadline() {
        let clock = SetupClock::until(Some(Duration::from_secs(1)));
        let before = clock.deadline().unwrap();
        clock.extend(Duration::from_secs(60));
        assert_eq!(clock.deadline().unwrap(), before + Duration::from_secs(60));
        clock.stop();
        assert_eq!(clock.deadline(), None);
        clock.extend(Duration::from_secs(60));
        assert_eq!(clock.deadline(), None);
    }

    /// Past the first exchange a read has a limit of its own, not the deadline.
    #[test]
    fn authentication_reads_under_the_keepalive_bound_else_connect_timeout() {
        let mut options = Options::default();
        assert_eq!(auth_read_limit(&options), None);
        options
            .apply_option(&UNLIMITED, "ConnectTimeout=7")
            .unwrap();
        assert_eq!(auth_read_limit(&options), Some(Duration::from_secs(7)));
        options
            .apply_option(&UNLIMITED, "ServerAliveInterval=2")
            .unwrap();
        options
            .apply_option(&UNLIMITED, "ServerAliveCountMax=3")
            .unwrap();
        assert_eq!(auth_read_limit(&options), keepalive_limit(&options));
        assert!(keepalive_limit(&options).is_some());
    }

    #[test]
    fn every_session_has_a_write_limit_and_keepalive_only_shortens_it() {
        let mut options = Options::default();
        assert_eq!(session_write_limit(&options), SESSION_WRITE_LIMIT);
        options
            .apply_option(&UNLIMITED, "ServerAliveInterval=2")
            .unwrap();
        options
            .apply_option(&UNLIMITED, "ServerAliveCountMax=1")
            .unwrap();
        assert_eq!(session_write_limit(&options), Duration::from_secs(2));
        let mut long = Options::default();
        long.apply_option(&UNLIMITED, "ServerAliveInterval=3000")
            .unwrap();
        assert_eq!(session_write_limit(&long), SESSION_WRITE_LIMIT);
    }

    /// Neither of these is fatal or ignored while authenticating (DESIGN.md section 2).
    #[test]
    fn during_auth_unimplemented_is_ignored_and_global_requests_are_answered() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let mut server = FakeServer::accept(&listener);
            let extras = |server: &mut FakeServer| {
                let mut unimplemented = Writer::message(msg::UNIMPLEMENTED);
                unimplemented.u32(3);
                server.send(&unimplemented.into_vec());
                let mut quiet = Writer::message(msg::GLOBAL_REQUEST);
                quiet.str("nobody-replies").bool(false);
                server.send(&quiet.into_vec());
                let mut asked = Writer::message(msg::GLOBAL_REQUEST);
                asked.str("keepalive@openssh.com").bool(true);
                server.send(&asked.into_vec());
            };
            server.expect(msg::SERVICE_REQUEST);
            // While awaiting the service's acceptance, and while awaiting a reply.
            extras(&mut server);
            let mut accept = Writer::message(msg::SERVICE_ACCEPT);
            accept.str("ssh-userauth");
            server.send(&accept.into_vec());
            assert_eq!(
                server.reader.read_packet().unwrap()[0],
                msg::REQUEST_FAILURE
            );
            server.expect(msg::USERAUTH_REQUEST);
            extras(&mut server);
            assert_eq!(
                server.reader.read_packet().unwrap()[0],
                msg::REQUEST_FAILURE
            );
            server.send(&[msg::USERAUTH_SUCCESS]);
        });
        let stream = TcpStream::connect(address).unwrap();
        stream.set_read_timeout(Some(LIMIT)).unwrap();
        let identities = test_identity();
        let logger = quiet();
        let login = Login {
            user: "u",
            identities: &identities,
            prompts: 3,
            batch: true,
            logger: &logger,
            terminal: None,
        };
        let limits = SetupLimits {
            clock: SetupClock::default(),
            auth_read: Some(LIMIT),
        };
        establish(
            stream,
            client_env(),
            DEFAULT_KEX.to_vec(),
            &login,
            crate::signature::ALGORITHMS,
            limits,
        )
        .unwrap();
        server.join().unwrap();
    }

    #[test]
    fn a_connection_lost_after_the_status_returns_the_status() {
        let logger = quiet();
        let lost = |error, status| lost_connection(error, status, &logger, "h").unwrap();
        let eof = || Error::Io(io::ErrorKind::UnexpectedEof.into());
        let reset = || Error::Io(io::ErrorKind::ConnectionReset.into());
        let timeout = || Error::Io(io::ErrorKind::TimedOut.into());
        for error in [eof, reset, timeout] {
            assert_eq!(lost(error(), Some(7)), 7);
        }
        assert_eq!(lost(Error::Disconnected(String::new()), Some(7)), 7);
        assert_eq!(lost(Error::Disconnected("bye".into()), Some(7)), 7);
        // Without one nothing has changed.
        assert_eq!(lost(eof(), None), EXIT_FAILURE);
        assert_eq!(lost(timeout(), None), EXIT_FAILURE);
        assert!(lost_connection(reset(), None, &logger, "h").is_err());
        assert!(lost_connection(Error::protocol("bad"), Some(7), &logger, "h").is_err());
    }

    #[test]
    fn a_long_command_is_refused_by_name_before_anything_connects() {
        check_command_length(&vec![b'x'; MAX_REMOTE_COMMAND]).unwrap();
        let text = check_command_length(&vec![b'x'; 100 * 1024])
            .err()
            .unwrap()
            .to_string();
        assert!(text.contains("remote command is too long"), "{text}");
        assert!(text.contains("102400"), "{text}");
        // What is admitted does go out as one packet.
        let mut request = channel_request(0, "exec", true);
        request.string(&vec![b'x'; MAX_REMOTE_COMMAND]);
        PacketWriter::new(Vec::new())
            .write_packet(request.as_slice())
            .unwrap();
    }

    #[test]
    fn a_host_is_held_to_what_openssh_calls_a_valid_hostname() {
        for good in ["a", "host.example", "[::1]", "::1", "a-b_c", "x%y"] {
            assert_eq!(checked_host(good).unwrap(), good);
        }
        for bad in [
            "",
            "-oProxyCommand=x",
            "a b",
            "a\tb",
            "a\nb",
            "a,b",
            "a*",
            "a?",
            "a|b",
            "a;b",
            "a&b",
            "$a",
            "a`b",
            "a'b",
            "a\"b",
            "a\\b",
            "a<b",
            "a>b",
            "(a)",
            "{a}",
        ] {
            assert!(checked_host(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn identity_falls_back_on_the_real_uids_entry() {
        let table =
            "root:x:0:0:root:/root:/bin/sh\nbad line\nuser:x:1000:100::/home/user:/bin/sh\n";
        assert_eq!(
            passwd_entry(table, 1000),
            Some(("user".to_string(), "/home/user".to_string()))
        );
        assert_eq!(passwd_entry(table, 5), None);
        let entry = || Some(("user".to_string(), "/home/user".to_string()));
        let none = |_: &str| None;
        assert_eq!(
            local_identity(none, entry),
            (PathBuf::from("/home/user"), Some("user".to_string()))
        );
        // No entry at all is no user, not somebody called `unknown`.
        assert_eq!(local_identity(none, || None), (PathBuf::from("/"), None));
        let empty = |_: &str| Some(OsString::new());
        assert_eq!(
            local_identity(empty, entry),
            (PathBuf::from("/home/user"), Some("user".to_string()))
        );
        // The environment still comes first, each variable on its own.
        let logname = |name: &str| (name == "LOGNAME").then(|| OsString::from("other"));
        assert_eq!(
            local_identity(logname, entry),
            (PathBuf::from("/home/user"), Some("other".to_string()))
        );
        let home = |name: &str| (name == "HOME").then(|| OsString::from("/h"));
        assert_eq!(
            local_identity(home, entry),
            (PathBuf::from("/h"), Some("user".to_string()))
        );
        let both = |name: &str| match name {
            "HOME" => Some(OsString::from("/h")),
            "USER" => Some(OsString::from("me")),
            _ => None,
        };
        assert_eq!(
            local_identity(both, || panic!("no need to read the table")),
            (PathBuf::from("/h"), Some("me".to_string()))
        );
    }

    /// Fails with `EAGAIN` before every byte, as a full non-blocking pipe does.
    #[derive(Default)]
    struct Busy {
        data: Vec<u8>,
        busy: bool,
    }

    impl Write for Busy {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.busy = !self.busy;
            if self.busy {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            self.data
                .extend_from_slice(data.get(..1).unwrap_or_default());
            Ok(data.len().min(1))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Read for Busy {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.busy = !self.busy;
            if self.busy {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let Some(next) = self.data.pop() else {
                return Ok(0);
            };
            out[0] = next;
            Ok(1)
        }
    }

    #[test]
    fn an_inherited_nonblocking_stream_loses_nothing() {
        let mut out = Patient(Busy::default());
        out.write_all(b"every byte").unwrap();
        out.flush().unwrap();
        assert_eq!(out.0.data, b"every byte");
        let mut input = Patient(Busy {
            data: b"cba".to_vec(),
            busy: false,
        });
        let mut read = Vec::new();
        input.read_to_end(&mut read).unwrap();
        assert_eq!(read, b"abc");
    }

    #[test]
    fn hashing_that_cannot_get_randomness_records_nothing_in_the_clear() {
        let fails = |_: &mut [u8; 20]| Err(io::ErrorKind::NotFound.into());
        assert!(line_to_record("h", HOST_KEY_ALGORITHM, "KEY", true, fails).is_err());
        let line = line_to_record(
            "h",
            HOST_KEY_ALGORITHM,
            "KEY",
            true,
            |salt: &mut [u8; 20]| {
                salt.fill(1);
                Ok(())
            },
        )
        .unwrap();
        assert!(line.starts_with("|1|"), "{line}");
        // Not asked for, nothing is needed from it.
        let line = line_to_record("h", HOST_KEY_ALGORITHM, "KEY", false, fails).unwrap();
        assert_eq!(line, "h ssh-ed25519 KEY\n");
    }

    /// Fails closed as a mismatch does, and says what is actually wrong.
    #[test]
    fn a_corrupt_pin_is_named_as_one() {
        let dir = td_fs::TempDir::new("td-ssh-corrupt-pin").unwrap();
        let file = dir.path().join("known_hosts");
        let real = base64(&kex::ed25519_public_blob(&[1; 32]));
        fs::write(&file, "h ssh-ed25519 AAAAbroken\n").unwrap();
        let check = check_for(Strict::No, vec![file.clone()]);
        let (verdict, _) = check.read_files(HOST_KEY_ALGORITHM, &real).unwrap();
        assert_eq!(verdict, Verdict::Corrupt(format!("{}:1", file.display())));
        let mut check = check_for(Strict::No, vec![file.clone()]);
        let text = check
            .check(&kex::ed25519_public_blob(&[1; 32]))
            .err()
            .unwrap()
            .to_string();
        assert!(text.contains("verification failed"), "{text}");
        // A changed key among them is the graver reading.
        let other = base64(&kex::ed25519_public_blob(&[2; 32]));
        fs::write(
            &file,
            format!("h ssh-ed25519 AAAAbroken\nh ssh-ed25519 {other}\n"),
        )
        .unwrap();
        let check = check_for(Strict::No, vec![file]);
        assert_eq!(
            check.read_files(HOST_KEY_ALGORITHM, &real).unwrap().0,
            Verdict::Mismatch
        );
    }

    /// A refused terminal is told once and stdin still starts, cooked.
    #[test]
    fn a_refused_pty_is_told_and_the_session_goes_on() {
        let (mut conn, wire) = test_conn();
        let mut session = test_session();
        session.want_tty = true;
        let raw = Arc::new(Mutex::new(None));
        let told = raw.clone();
        session.start_stdin = Some(Box::new(move |_, _, went_raw| {
            *told.lock().unwrap() = Some(went_raw.is_some());
        }));
        session.on_message(&confirmation(9), 0, &mut conn).unwrap();
        // Nothing is started before the answer.
        assert_eq!(*raw.lock().unwrap(), None);
        let names: Vec<String> = wire
            .messages()
            .iter()
            .map(|packet| {
                let mut reader = Reader::new(&packet[1..]);
                let _ = reader.u32().unwrap();
                let name = reader.str().unwrap().to_string();
                assert!(reader.bool().unwrap(), "{name} asks for no reply");
                name
            })
            .collect();
        assert_eq!(names, ["pty-req", "exec"]);
        let failure = {
            let mut message = Writer::message(msg::CHANNEL_FAILURE);
            message.u32(SESSION_CHANNEL);
            message.into_vec()
        };
        session.on_message(&failure, 0, &mut conn).unwrap();
        assert_eq!(*raw.lock().unwrap(), Some(false));
        assert!(session.guard.is_none());
        // The next failure is the session's, and that one is fatal.
        assert!(session.on_message(&failure, 0, &mut conn).is_err());
    }

    #[test]
    fn a_granted_pty_starts_stdin_without_raw_when_stdin_is_no_terminal() {
        let (mut conn, _wire) = test_conn();
        let mut session = test_session();
        session.want_tty = true;
        let raw = Arc::new(Mutex::new(None));
        let told = raw.clone();
        session.start_stdin = Some(Box::new(move |_, _, went_raw| {
            *told.lock().unwrap() = Some(went_raw.is_some());
        }));
        session.on_message(&confirmation(9), 0, &mut conn).unwrap();
        let success = {
            let mut message = Writer::message(msg::CHANNEL_SUCCESS);
            message.u32(SESSION_CHANNEL);
            message.into_vec()
        };
        session.on_message(&success, 0, &mut conn).unwrap();
        assert_eq!(*raw.lock().unwrap(), Some(false));
        // The session's own, a success like any other.
        session.on_message(&success, 0, &mut conn).unwrap();
        assert!(session.pending.is_empty());
    }

    #[test]
    fn a_broken_stdout_says_eow_once_and_goes_on_granting_window() {
        let (mut conn, wire) = test_conn();
        let mut session = test_session();
        session.on_message(&confirmation(9), 0, &mut conn).unwrap();
        let before = wire.messages().len();
        session.on_stdout_broken(&mut conn).unwrap();
        let packets = wire.messages();
        let mut reader = Reader::new(&packets[before][1..]);
        assert_eq!(reader.u32().unwrap(), 9);
        assert_eq!(reader.str().unwrap(), "eow@openssh.com");
        assert!(!reader.bool().unwrap());
        let mut data = Writer::message(msg::CHANNEL_DATA);
        data.u32(SESSION_CHANNEL).string(&[0; 1 << 15]);
        // Past the whole window: one shut on dead output would stop stderr with it.
        for _ in 0..100 {
            session.on_message(data.as_slice(), 0, &mut conn).unwrap();
        }
        let packets = wire.messages();
        assert!(packets[before + 1..]
            .iter()
            .all(|packet| packet[0] == msg::CHANNEL_WINDOW_ADJUST));
        assert!(packets.len() > before + 1, "no grant for dead output");
        assert!(session.exit_code.is_none());
    }

    fn test_identity() -> Vec<Identity<'static>> {
        let text = PrivateKey::from_seed_in(&UNLIMITED, &[5; 32], "")
            .unwrap()
            .to_file_in(&UNLIMITED, 1)
            .unwrap();
        vec![Identity {
            path: Path::new("/test/key"),
            file: PrivateKeyFile::parse(&UNLIMITED, &text).unwrap(),
        }]
    }

    #[test]
    fn a_rekey_during_authentication_completes_the_login() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let mut server = FakeServer::accept(&listener);
            server.expect(msg::SERVICE_REQUEST);
            let mut accept = Writer::message(msg::SERVICE_ACCEPT);
            accept.str("ssh-userauth");
            server.send(accept.as_slice());
            server.expect(msg::USERAUTH_REQUEST);
            let mut failure = Writer::message(msg::USERAUTH_FAILURE);
            failure.str("publickey").bool(false);
            server.send(failure.as_slice());
            // The client's next message crosses this KEXINIT, as one written
            // after a long passphrase prompt would.
            server.request_after_rekey();
            let mut ok = Writer::message(msg::USERAUTH_PK_OK);
            ok.str(HOST_KEY_ALGORITHM).string(&[0]);
            server.send(ok.as_slice());
            // And again, between the query and the signed request.
            server.request_after_rekey();
            server.send(&[msg::USERAUTH_SUCCESS]);
            server.kex.session_id()
        });
        let stream = TcpStream::connect(address).unwrap();
        stream.set_read_timeout(Some(LIMIT)).unwrap();
        let identities = test_identity();
        let logger = quiet();
        let login = Login {
            user: "u",
            identities: &identities,
            prompts: 3,
            batch: true,
            logger: &logger,
            terminal: None,
        };
        let limits = SetupLimits {
            clock: SetupClock::default(),
            auth_read: Some(LIMIT),
        };
        let established = establish(
            stream,
            client_env(),
            DEFAULT_KEX.to_vec(),
            &login,
            crate::signature::ALGORITHMS,
            limits,
        )
        .unwrap();
        assert_eq!(server.join().unwrap(), established.kex.session_id());
    }

    /// During authentication too, a server's exchange admits RFC 4253 section 7.1's
    /// transport-generic messages and refuses `EXT_INFO`.
    #[test]
    fn a_rekey_during_authentication_admits_only_generic_transport_messages() {
        for refused in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let server = thread::spawn(move || {
                let mut server = FakeServer::accept(&listener);
                server.expect(msg::SERVICE_REQUEST);
                if refused {
                    let init = server.kex.start(&mut server.env).unwrap();
                    server.send(&init);
                    let mut ext_info = Writer::message(msg::EXT_INFO);
                    ext_info.u32(0);
                    server.send(ext_info.as_slice());
                    // The client ends here; what it sent first is its business.
                    while server.reader.read_packet().is_ok() {}
                    return;
                }
                let mut debug = Writer::message(msg::DEBUG);
                debug.bool(false).str("mid-exchange").str("");
                let mut unimplemented = Writer::message(msg::UNIMPLEMENTED);
                unimplemented.u32(7);
                server.rekey_sending(&[
                    &[msg::IGNORE, 0, 0, 0, 0],
                    debug.as_slice(),
                    unimplemented.as_slice(),
                ]);
                let mut accept = Writer::message(msg::SERVICE_ACCEPT);
                accept.str("ssh-userauth");
                server.send(accept.as_slice());
                server.expect(msg::USERAUTH_REQUEST);
                let mut failure = Writer::message(msg::USERAUTH_FAILURE);
                failure.str("publickey").bool(false);
                server.send(failure.as_slice());
                server.expect(msg::USERAUTH_REQUEST);
                let mut ok = Writer::message(msg::USERAUTH_PK_OK);
                ok.str(HOST_KEY_ALGORITHM).string(&[0]);
                server.send(ok.as_slice());
                server.expect(msg::USERAUTH_REQUEST);
                server.send(&[msg::USERAUTH_SUCCESS]);
            });
            let stream = TcpStream::connect(address).unwrap();
            stream.set_read_timeout(Some(LIMIT)).unwrap();
            let identities = test_identity();
            let logger = quiet();
            let login = Login {
                user: "u",
                identities: &identities,
                prompts: 3,
                batch: true,
                logger: &logger,
                terminal: None,
            };
            let limits = SetupLimits {
                clock: SetupClock::default(),
                auth_read: Some(LIMIT),
            };
            let result = establish(
                stream,
                client_env(),
                DEFAULT_KEX.to_vec(),
                &login,
                crate::signature::ALGORITHMS,
                limits,
            );
            server.join().unwrap();
            match result {
                Ok(_) => assert!(!refused, "EXT_INFO mid-exchange was taken"),
                Err(error) => {
                    let error = error.to_string();
                    assert!(refused, "{error}");
                    assert!(error.contains("after the peer's KEXINIT"), "{error}");
                }
            }
        }
    }

    #[test]
    fn setup_stalled_at_any_step_times_out() {
        // A server that only exchanges versions, and one that stalls after KEX.
        for stall_after_kex in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let (done, hold) = mpsc::channel::<()>();
            let server = thread::spawn(move || {
                let parked = if stall_after_kex {
                    Err(FakeServer::accept(&listener))
                } else {
                    let (mut stream, _) = listener.accept().unwrap();
                    exchange_versions(&mut stream, false).unwrap();
                    Ok(stream)
                };
                let _ = hold.recv();
                drop(parked);
            });
            let stream = TcpStream::connect(address).unwrap();
            let mut options = Options::default();
            options
                .apply_option(&UNLIMITED, "ConnectTimeout=1")
                .unwrap();
            apply_socket_limits(&stream, &options).unwrap();
            let error = within_limit(move || {
                let identities = test_identity();
                let logger = quiet();
                let login = Login {
                    user: "u",
                    identities: &identities,
                    prompts: 3,
                    batch: true,
                    logger: &logger,
                    terminal: None,
                };
                let limits = SetupLimits {
                    clock: SetupClock::default(),
                    auth_read: Some(Duration::from_secs(1)),
                };
                establish(
                    stream,
                    client_env(),
                    DEFAULT_KEX.to_vec(),
                    &login,
                    crate::signature::ALGORITHMS,
                    limits,
                )
                .err()
                .unwrap()
            });
            assert!(is_timeout(&error), "{error}");
            drop(done);
            server.join().unwrap();
        }
    }

    #[test]
    fn a_junk_key_is_not_pinned_and_a_verified_one_is() {
        let dir = td_fs::TempDir::new("td-ssh-record").unwrap();
        let file = dir.path().join("known_hosts");
        let exchange = |tamper: bool| {
            let mut server_env = ServerEnv::new();
            let mut env = client_env();
            env.check = check_for(Strict::AcceptNew, vec![file.clone()]);
            let mut client = Kex::new(Role::Client, "SSH-2.0-a", "SSH-2.0-b", vec![kex::KEX_CURVE]);
            let mut server = Kex::new(Role::Server, "SSH-2.0-a", "SSH-2.0-b", DEFAULT_KEX.to_vec());
            let client_init = client.start(&mut env).unwrap();
            let server_init = server.start(&mut server_env).unwrap();
            let ecdh = client.on_message(&server_init, &mut env).unwrap();
            server.on_message(&client_init, &mut server_env).unwrap();
            let reply = server.on_message(&ecdh.send[0], &mut server_env).unwrap();
            let mut message = reply.send[0].clone();
            if tamper {
                let last = message.len() - 1;
                message[last] ^= 1;
            }
            assert_eq!(client.on_message(&message, &mut env).is_err(), tamper);
        };
        exchange(true);
        assert!(!file.exists(), "a junk key reached known_hosts");
        exchange(false);
        let recorded = fs::read_to_string(&file).unwrap();
        assert!(recorded.starts_with("h ssh-ed25519 "), "{recorded}");
    }

    #[test]
    fn a_host_key_alias_pins_a_nonstandard_port_verbatim() {
        // td-vm-guest's shape: `td-host KEY`, a non-22 Port, strict checking.
        let dir = td_fs::TempDir::new("td-ssh-alias").unwrap();
        let file = dir.path().join("known_hosts");
        let blob = kex::ed25519_public_blob(&[1; 32]);
        fs::write(&file, format!("td-host ssh-ed25519 {}\n", base64(&blob))).unwrap();
        let mut check = check_for(Strict::Yes, vec![file]);
        check.name = known_hosts::host_key_name(Some("td-host"), "10.0.0.5", 2222);
        check.check(&blob).unwrap();
    }
}
