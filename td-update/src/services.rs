//! td-admin's service verbs (SERVICES.md, "Operations"): the client's
//! staging of a bundle or config file, and the jobs that install, update,
//! roll back and remove a service. `service_store` holds the files; what a
//! job runs goes through `Host`, so its flow is tested without a machine.

use super::{fixed, record, Shared, OPERATION_GROUP, SOCKET};
use crate::bundle_tree::at;
use crate::service_store::{
    self as store, append, make, push, say, Account, Bundle, Places, Pointers, ADMISSION,
};
use crate::{io, present, service_bundle as bundle, Result, O_NOFOLLOW, O_NONBLOCK};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

/// The client's staging directory, the SSH account's own.
pub(super) const INCOMING: &str = "/var/lib/td-admin/incoming";
const INPUT: &str = "input";
const LOCK: &str = "lock";
const SVC: &str = "/bin/td-svc";
const FIRSTBOOT: &str = "/bin/td-firstboot";
/// How often a job asks td-svc again, and how long every unit must stay up
/// before the service counts as started: a daemon without a readiness probe
/// is ready the moment it runs.
const POLL: Duration = Duration::from_millis(500);
const SETTLE: Duration = Duration::from_secs(3);
/// How long `services-prepare` may take.
const PREPARE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verb<'a> {
    Install {
        name: &'a str,
        digest: &'a str,
        reboot: bool,
    },
    Update {
        name: &'a str,
        digest: &'a str,
        forward_only: bool,
        reboot: bool,
    },
    Rollback {
        name: &'a str,
        restore: bool,
    },
    Remove {
        name: &'a str,
    },
    Status {
        name: Option<&'a str>,
    },
    /// The client adds the digest of the bytes it staged.
    Config {
        name: &'a str,
        file: &'a str,
        digest: Option<&'a str>,
    },
    Logs {
        name: &'a str,
        unit: &'a str,
    },
}

const HELP: &str = "service-install NAME SHA256 [--no-reboot] | service-update NAME SHA256 [--forward-only] [--no-reboot] | service-rollback NAME [--restore] | service-remove NAME | service-status [NAME] | service-config NAME FILE | service-logs NAME UNIT\nA bundle or config file is read from stdin: ssh td-admin@HOST service-install NAME SHA256 < NAME-SHA256.nar\n";
/// The answer to a job asked for while another runs.
pub(super) const BUSY: &str = "another admin job is running; nothing new was started";

pub(super) fn help() -> String {
    say(format_args!("{}{HELP}", super::HELP))
}

/// The service verb `words` spell; anything else is no admin command.
pub(super) fn parse<'a>(words: &[&'a str]) -> Result<Verb<'a>> {
    verb(words).ok_or_else(help)
}

impl Verb<'_> {
    /// A queued job's first status: whether it may reboot, and its name.
    pub(super) fn queued(&self) -> (bool, &'static str) {
        match *self {
            Verb::Install { reboot, .. } => (reboot, "service-install"),
            Verb::Update { reboot, .. } => (reboot, "service-update"),
            Verb::Rollback { .. } => (true, "service-rollback"),
            Verb::Remove { .. } => (false, "service-remove"),
            Verb::Config { .. } => (false, "service-config"),
            Verb::Status { .. } => (false, "service-status"),
            Verb::Logs { .. } => (false, "service-logs"),
        }
    }
}

fn verb<'a>(words: &[&'a str]) -> Option<Verb<'a>> {
    let (verb, words) = words.split_first()?;
    let (name, rest) = match words.split_first() {
        Some((name, rest)) => (*name, rest),
        None if *verb == "service-status" => return Some(Verb::Status { name: None }),
        None => return None,
    };
    if !bundle::is_service_name(name) {
        return None;
    }
    // Each flag at most once, in any order.
    let flags = |flags: &[&str], known: &[&str]| {
        flags.iter().enumerate().all(|(index, flag)| {
            known.contains(flag) && !flags.iter().take(index).any(|earlier| earlier == flag)
        })
    };
    match (*verb, rest) {
        ("service-install", [digest, rest @ ..])
            if bundle::is_digest(digest) && flags(rest, &["--no-reboot"]) =>
        {
            Some(Verb::Install {
                name,
                digest,
                reboot: rest.is_empty(),
            })
        }
        ("service-update", [digest, rest @ ..])
            if bundle::is_digest(digest) && flags(rest, &["--forward-only", "--no-reboot"]) =>
        {
            Some(Verb::Update {
                name,
                digest,
                forward_only: rest.contains(&"--forward-only"),
                reboot: !rest.contains(&"--no-reboot"),
            })
        }
        ("service-rollback", rest) if flags(rest, &["--restore"]) => Some(Verb::Rollback {
            name,
            restore: !rest.is_empty(),
        }),
        ("service-remove", []) => Some(Verb::Remove { name }),
        ("service-status", []) => Some(Verb::Status { name: Some(name) }),
        ("service-config", [file, digest @ ..])
            if bundle::is_service_name(file)
                && digest.len() <= 1
                && digest.iter().all(|digest| bundle::is_digest(digest)) =>
        {
            Some(Verb::Config {
                name,
                file,
                digest: digest.first().copied(),
            })
        }
        ("service-logs", [unit]) => Some(Verb::Logs { name, unit }),
        _ => None,
    }
}

/// What the client stages from its stdin for `verb`: the digest the bytes
/// must have, if the operator named one, and their bound.
fn input<'a>(verb: &Verb<'a>) -> Option<(Option<&'a str>, u64)> {
    match *verb {
        Verb::Install { digest, .. } | Verb::Update { digest, .. } => {
            Some((Some(digest), store::MAX_BUNDLE))
        }
        Verb::Config { .. } => Some((None, store::MAX_CONFIG)),
        _ => None,
    }
}

/// Submit `words`, first staging stdin where the service reads it when the
/// verb takes a bundle or a file. One client stages at a time, and holds
/// the staging lock until the service has answered and so taken the file.
pub(super) fn client(words: &[&str], verb: &Verb<'_>) -> Result<String> {
    if matches!(
        verb,
        Verb::Config {
            digest: Some(_),
            ..
        }
    ) {
        return Err("service-config takes a service and a file name; the file is stdin".into());
    }
    let Some((expected, limit)) = input(verb) else {
        return super::exchange(SOCKET, words);
    };
    let directory = Path::new(INCOMING);
    let (lock, digest) = stage(directory, &mut std::io::stdin().lock(), expected, limit)?;
    let mut request = Vec::new();
    for word in words {
        push(&mut request, *word)?;
    }
    if expected.is_none() {
        push(&mut request, digest.as_str())?;
    }
    let reply = super::exchange(SOCKET, &request);
    // Gone already, unless the service refused the request.
    let _ = fs::remove_file(at(&ADMISSION, directory, INPUT)?);
    drop(lock);
    reply
}

/// `from`'s bytes as `directory/input`, with the lock that keeps another
/// client from replacing them, and their digest. Only the account whose
/// directory it is may: a lock another made would shut it out.
fn stage(
    directory: &Path,
    from: &mut impl Read,
    expected: Option<&str>,
    limit: u64,
) -> Result<(File, String)> {
    let owner = io(fs::metadata(directory), "inspect the staging directory")?.uid();
    let uid = io(fs::metadata("/proc/self"), "read the caller's identity")?.uid();
    if owner != uid {
        return Err(say(format_args!(
            "{} belongs to UID {owner}, not {uid}; use the dedicated admin SSH key",
            directory.display()
        )));
    }
    let lock = io(
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(at(&ADMISSION, directory, LOCK)?),
        "open the staging lock",
    )?;
    lock.try_lock()
        .map_err(|e| say(format_args!("another transfer is running: {e}")))?;
    let path = at(&ADMISSION, directory, INPUT)?;
    // What an interrupted transfer left.
    match fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(say(format_args!("remove an interrupted transfer: {e}")))
        }
        _ => {}
    }
    let mut file = io(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path),
        "stage the input",
    )?;
    let digest = store::copy_hashed(from, &mut file, limit).and_then(|digest| match expected {
        Some(expected) if expected != digest => Err(say(format_args!(
            "refused: the bytes received are {digest}, not {expected}"
        ))),
        _ => Ok(digest),
    });
    if digest.is_err() {
        let _ = fs::remove_file(&path);
    }
    Ok((lock, digest?))
}

/// The file a client staged, taken from its directory.
fn take_staged(directory: &Path, limit: u64) -> Result<File> {
    let path = at(&ADMISSION, directory, INPUT)?;
    let file = io(
        OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | O_NONBLOCK)
            .open(&path),
        "open the staged input",
    )?;
    let metadata = io(file.metadata(), "inspect the staged input")?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err("the staged input is not a bounded regular file".into());
    }
    // A link its account made to a file only root may read is not its own.
    let owner = io(
        fs::symlink_metadata(directory),
        "inspect the staging directory",
    )?
    .uid();
    if metadata.uid() != owner || metadata.nlink() != 1 {
        return Err("the staged input is not its account's own file".into());
    }
    io(fs::remove_file(&path), "take the staged input")?;
    Ok(file)
}

/// Name the service `text` reports on, in a line of its own.
pub(super) fn name_in(text: &mut String, name: &str) -> Result<()> {
    append(text, format_args!("service {name}\n"))
}

/// One job, holding what its thread needs.
#[derive(Debug)]
pub(super) struct Job {
    name: String,
    /// The bundle or config bytes' digest and their staged file.
    input: Option<(String, File)>,
    kind: Kind,
}

#[derive(Debug)]
enum Kind {
    Install { reboot: bool },
    Update { forward_only: bool, reboot: bool },
    Rollback { restore: bool },
    Remove,
    Config { file: String },
}

impl Job {
    pub(super) fn name(&self) -> &str {
        &self.name
    }

    /// The job `verb` asks for, taking the file its client staged.
    pub(super) fn new(verb: &Verb<'_>) -> Result<Self> {
        let (name, digest, kind) = match *verb {
            Verb::Install {
                name,
                digest,
                reboot,
            } => (name, Some(digest), Kind::Install { reboot }),
            Verb::Update {
                name,
                digest,
                forward_only,
                reboot,
            } => (
                name,
                Some(digest),
                Kind::Update {
                    forward_only,
                    reboot,
                },
            ),
            Verb::Rollback { name, restore } => (name, None, Kind::Rollback { restore }),
            Verb::Remove { name } => (name, None, Kind::Remove),
            Verb::Config { name, file, digest } => (
                name,
                Some(digest.ok_or("the client named no digest")?),
                Kind::Config {
                    file: make(format_args!("{file}"))?,
                },
            ),
            Verb::Status { .. } | Verb::Logs { .. } => return Err("invalid job request".into()),
        };
        let input = match (digest, input(verb)) {
            (Some(digest), Some((_, limit))) => Some((
                make(format_args!("{digest}"))?,
                take_staged(Path::new(INCOMING), limit)?,
            )),
            _ => None,
        };
        Ok(Self {
            name: make(format_args!("{name}"))?,
            input,
            kind,
        })
    }

    fn run(self, host: &mut impl Host, places: &Places) -> Result<()> {
        let name = self.name.as_str();
        if !matches!(self.kind, Kind::Remove) {
            store::interface(places)?;
        }
        match (self.kind, self.input) {
            (Kind::Install { reboot }, Some((digest, staged))) => {
                install(host, places, name, &digest, staged, None, reboot)
            }
            (
                Kind::Update {
                    forward_only,
                    reboot,
                },
                Some((digest, staged)),
            ) => install(
                host,
                places,
                name,
                &digest,
                staged,
                Some(forward_only),
                reboot,
            ),
            (Kind::Rollback { restore }, None) => rollback(host, places, name, restore),
            (Kind::Remove, None) => remove(host, places, name),
            (Kind::Config { file }, Some((digest, mut staged))) => {
                let input = store::admit(places, &mut staged, &digest, store::MAX_CONFIG)?;
                let bytes = store::read_open(input, Path::new(INPUT), store::MAX_CONFIG)?;
                host.begin()?;
                store::configure(places, name, &file, &bytes)?;
                host.note(
                    "configured",
                    &say(format_args!("service {name}\nfile {file}\nsha256 {digest}")),
                )
            }
            _ => Err("the job is missing its input".into()),
        }
    }
}

/// What a job needs of the machine besides the files `Places` names.
trait Host {
    /// Run an image tool to its end and return what it printed.
    fn tool(&mut self, argv: &[&str]) -> Result<String>;
    /// Run a bundle's backup or restore command over `directory`.
    fn state_tool(&mut self, argv: &[String], directory: &Path, limit: Duration) -> Result<()>;
    /// Record the job's phase.
    fn note(&mut self, phase: &str, detail: &str) -> Result<()>;
    /// Fail if the job was cancelled.
    fn checkpoint(&mut self) -> Result<()>;
    /// The same, and refuse a later cancellation.
    fn begin(&mut self) -> Result<()>;
    fn reboot(&mut self) -> Result<()>;
    fn image_tool(&self, path: &str) -> bool;
    fn pause(&mut self, time: Duration);
    fn now(&self) -> Duration;
}

/// Install a new service, or with `update` replace its bundle; `update`
/// says whether the operator gives up a way back from a state change.
fn install(
    host: &mut impl Host,
    places: &Places,
    name: &str,
    digest: &str,
    mut staged: File,
    update: Option<bool>,
    reboot: bool,
) -> Result<()> {
    let service = places.service(name)?;
    let held = Pointers::read(&service)?;
    match (&held.current, update) {
        (Some(_), None) => {
            return Err(say(format_args!(
                "{name} is already installed; use service-update"
            )))
        }
        (None, Some(_)) => {
            return Err(say(format_args!(
                "{name} is not installed; use service-install"
            )))
        }
        (Some(current), Some(_)) if current == digest => {
            return Err(say(format_args!("{name} already runs {digest}")))
        }
        _ => {}
    }
    all_published(host, places)?;
    let old = held
        .current
        .as_deref()
        .map(|digest| store::load(places, name, digest))
        .transpose()?;
    host.note(
        "verifying",
        &say(format_args!("service {name}\nbundle {digest}")),
    )?;
    let input = store::admit(places, &mut staged, digest, store::MAX_BUNDLE)?;
    drop(staged);
    host.checkpoint()?;
    // What an interrupted job left.
    let keep = [held.current.as_deref(), held.previous.as_deref()];
    store::prune(&service, &keep)?;
    store::unpack(places, name, digest, input, |tool| host.image_tool(tool))?;
    let change = (|| {
        let new = store::load(places, name, digest)?;
        let state = match &old {
            Some(old) => moved_state(old, &new, update.unwrap_or_default())?,
            None => State::Kept,
        };
        Ok((new, state))
    })();
    let (new, state) = match change {
        Ok(change) => change,
        Err(error) => {
            store::prune(&service, &keep)?;
            return Err(error);
        }
    };
    Change {
        name,
        service: &service,
        old: old.as_ref(),
        new: &new,
        previous: held.previous.as_deref(),
        state,
        reboot,
        done: if old.is_some() {
            "updated"
        } else {
            "installed"
        },
    }
    .run(host, places)
}

/// td-svc admits every service's units or none, so no bundle changes while
/// any service's accounts wait for a boot. The named service's own count
/// too: until then neither its current units nor its previous ones are
/// surely the ones that run. td-firstboot says which are published; what it
/// records to say so is what each service's rows must be anyway.
fn all_published(host: &mut impl Host, places: &Places) -> Result<()> {
    for service in store::services(places)? {
        let path = places.service(&service)?;
        let Some(current) = Pointers::read(&path)?.current else {
            continue;
        };
        let accounts = record_accounts(host, &store::tree(&path, &current)?)
            .map_err(|error| say(format_args!("{service}: {error}")))?;
        if accounts.iter().any(|account| account.pending) {
            return Err(say(format_args!(
                "service {service} waits for the next boot to publish its accounts, and td-svc \
                 loads no service's units until then; reboot first, or service-remove {service}"
            )));
        }
    }
    Ok(())
}

/// What an update from `old` to `new` does about the service's state.
fn moved_state(old: &Bundle, new: &Bundle, forward_only: bool) -> Result<State> {
    let (from, to) = (old.state_version, new.state_version);
    if from == to {
        return Ok(State::Kept);
    }
    if to < from {
        return Err(say(format_args!(
            "the bundle's state version {to} is older than the installed {from}; a migration \
             runs forward only"
        )));
    }
    if forward_only {
        return Ok(State::ForwardOnly);
    }
    if old.backup.is_some() {
        return Ok(State::BackedUp);
    }
    Err(say(format_args!(
        "the update moves state version {from} to {to} and the installed bundle declares no \
         backup; --forward-only accepts that nothing can undo it"
    )))
}

/// Swap `current` and `previous`.
fn rollback(host: &mut impl Host, places: &Places, name: &str, restore: bool) -> Result<()> {
    let service = places.service(name)?;
    let held = Pointers::read(&service)?;
    let (Some(current), Some(previous)) = (&held.current, &held.previous) else {
        return Err(say(format_args!(
            "{name} has no previous bundle to roll back to"
        )));
    };
    if current == previous {
        return Err(say(format_args!(
            "{name} has no previous bundle to roll back to"
        )));
    }
    all_published(host, places)?;
    let old = store::load(places, name, current)?;
    let new = store::load(places, name, previous)?;
    // The image may be another than the one that admitted it.
    let tree = store::tree(&service, previous)?;
    store::supported(places, &tree, &|tool: &str| host.image_tool(tool))?;
    let state = if restore {
        if new.restore.is_none() || !present(&store::backup_path(&service, previous)?)? {
            return Err(say(format_args!(
                "there is no backup of the state {previous} had"
            )));
        }
        State::Restored
    } else if old.state_version == new.state_version {
        State::Kept
    } else {
        return Err(say(format_args!(
            "{current} moved the state from version {} to {}; --restore puts back the backup \
             made then and loses what was written since",
            new.state_version, old.state_version
        )));
    };
    Change {
        name,
        service: &service,
        old: Some(&old),
        new: &new,
        previous: Some(previous),
        state,
        reboot: true,
        done: "rolled back",
    }
    .run(host, places)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Both bundles use the state as it is.
    Kept,
    /// The new bundle migrates it, after the old one backed it up.
    BackedUp,
    /// The new bundle migrates it, and nothing can undo that.
    ForwardOnly,
    /// The new bundle's backup replaces it.
    Restored,
}

/// How far a change got, which with `State` decides what its failure leaves
/// (SERVICES.md, "Failure handling").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reached {
    /// Nothing that runs has changed.
    Nothing,
    /// The old units may be stopped; what they left is as it was.
    Stopped,
    /// The state may be the backup's, and the pointers and the table the
    /// new bundle's. None of its units has run.
    Moved,
    /// A new unit may have run.
    Started,
    /// The new bundle is current; its units run, or wait for a boot.
    Current,
}

/// One bundle replacing another, or none, as `current`.
struct Change<'a> {
    name: &'a str,
    service: &'a Path,
    old: Option<&'a Bundle>,
    new: &'a Bundle,
    /// `previous` before the change.
    previous: Option<&'a str>,
    state: State,
    /// Whether to reboot when boot has accounts to publish.
    reboot: bool,
    done: &'static str,
}

impl Change<'_> {
    fn old_digest(&self) -> Option<&str> {
        self.old.map(|old| old.digest.as_str())
    }

    fn detail(&self) -> Result<String> {
        let mut detail = make(format_args!(
            "service {}\nbundle {}\ncommit {}\nstate-version {}\n",
            self.name, self.new.digest, self.new.commit, self.new.state_version
        ))?;
        if let Some(old) = self.old {
            append(
                &mut detail,
                format_args!(
                    "previous {}\nprevious-commit {}\nprevious-state-version {}\n",
                    old.digest, old.commit, old.state_version
                ),
            )?;
        }
        Ok(detail)
    }

    fn run(&self, host: &mut impl Host, places: &Places) -> Result<()> {
        let mut reached = Reached::Nothing;
        let ended = self.steps(host, places, &mut reached);
        ended.map_err(|error| self.recover(host, places, reached, &error))
    }

    /// The change, saying how far it got before each step that goes further.
    fn steps(&self, host: &mut impl Host, places: &Places, reached: &mut Reached) -> Result<()> {
        let detail = self.detail()?;
        host.begin()?;
        let (accounts, table) = self.prepare(host, places)?;
        let pending = accounts.iter().any(|account| account.pending);
        // Until boot publishes a new account nothing can start as it, so
        // the old units keep serving unless their state is about to change.
        if self.old.is_some()
            && (!pending || matches!(self.state, State::BackedUp | State::Restored))
        {
            host.note("stopping", &detail)?;
            *reached = Reached::Stopped;
            // The old units run, and one the new bundle dropped may need
            // one it kept.
            stop(host, [self.old, Some(self.new)])?;
            self.back_up(host, places)?;
        }
        *reached = Reached::Stopped;
        let tree = store::tree(self.service, &self.new.digest)?;
        store::state_directories(places, self.name, &tree, &accounts, true)?;
        if self.state != State::BackedUp {
            self.drop_stale()?;
        }
        if self.state == State::Restored {
            self.put_back(host, reached)?;
        }
        host.note("switching", &detail)?;
        *reached = Reached::Moved;
        self.switch(places, &table)?;
        if !pending {
            prepare_runtime(host)?;
            if let Err(error) = host.tool(&[SVC, "reload"]) {
                // A refused table starts nothing; a lost answer may have.
                if !at_rest(host, self.new) {
                    *reached = Reached::Started;
                }
                return Err(error);
            }
            *reached = Reached::Started;
            host.note("starting", &detail)?;
            start(host, self.new)?;
        }
        *reached = Reached::Current;
        self.commit()?;
        if pending && !self.reboot {
            return host.note(
                self.done,
                &say(format_args!(
                    "{detail}its accounts and units start at the next boot\n"
                )),
            );
        }
        host.note(self.done, &detail)?;
        if pending {
            host.note("reboot requested", &detail)?;
            return host.reboot();
        }
        Ok(())
    }

    /// What `error` leaves, by how far the change got, and the report of it.
    fn recover(
        &self,
        host: &mut impl Host,
        places: &Places,
        reached: Reached,
        error: &str,
    ) -> String {
        match (reached, self.state) {
            (Reached::Nothing, _) => {
                let rows = self.old_accounts(host).map(drop);
                match rows.and(self.prune_new()) {
                    Ok(()) => say(format_args!("{error}")),
                    Err(second) => say(format_args!("{error}\nundoing the preparation: {second}")),
                }
            }
            (Reached::Stopped, state) => {
                let rows = self.old_rows(host, places);
                let started = self.old.map_or(Ok(()), |old| start(host, old));
                // A restore that was about to begin had said so.
                let selected = match self.old_digest() {
                    Some(old) if state == State::Restored && started.is_ok() => {
                        store::select(self.service, false, old, self.previous)
                    }
                    _ => Ok(()),
                };
                match rows.and(started).and(selected).and(self.prune_new()) {
                    Ok(()) => say(format_args!("{error}\nnothing changed")),
                    Err(second) => say(format_args!(
                        "{error}\ngoing on with the old bundle failed too: {second}"
                    )),
                }
            }
            (Reached::Moved, State::Restored) => {
                // The old bundle must not meet the state from before it.
                let stopped = stop(host, [Some(self.new), self.old]);
                let rows = self.old_rows(host, places);
                let (served, previous) = self.point_back(places);
                // Every other service's units require services-prepare too.
                let served = served.and_then(|()| prepare_runtime(host));
                let back = match stopped.and(rows).and(served).and(previous) {
                    Ok(()) => String::new(),
                    Err(second) => say(format_args!("\nputting the old bundle back: {second}")),
                };
                say(format_args!(
                    "{error}{back}\nrestore failed: {0}'s units are stopped and its state may be \
                     the backup's in part or whole; service-rollback {0} --restore tries again, \
                     and a reboot before that starts {1} on the state as it is",
                    self.name,
                    self.old_digest().unwrap_or("none")
                ))
            }
            (Reached::Moved, _) | (Reached::Started, State::Kept) => {
                let old = self.old_digest().unwrap_or("none");
                match self.go_back(host, places) {
                    Ok(()) => say(format_args!("{error}\nrestored {old}")),
                    Err(second) => say(format_args!(
                        "{error}\nrestore failed: {second}\nthe job tried to go back to {old}; \
                         service-status says what is current"
                    )),
                }
            }
            (Reached::Started, state) => {
                let kept = self.commit().err().unwrap_or_default();
                let next = if state == State::Restored {
                    "its state is the backup's; install a fixed bundle"
                } else {
                    "install a fixed bundle, or run service-rollback --restore if a backup was \
                     made"
                };
                say(format_args!(
                    "failed after state change: {error}\n{} stays current; {next}\n{kept}",
                    self.new.digest
                ))
            }
            (Reached::Current, _) => say(format_args!(
                "{error}\n{} stays current; only finishing the job failed",
                self.new.digest
            )),
        }
    }

    /// Everything that can refuse the change while nothing has changed for
    /// what runs: the accounts, what holds the directories' names, and
    /// td-svc's check of the table the change would publish, which is
    /// returned.
    fn prepare(&self, host: &mut impl Host, places: &Places) -> Result<(Vec<Account>, String)> {
        let tree = store::tree(self.service, &self.new.digest)?;
        let accounts = record_accounts(host, &tree)?;
        let first = &self.new.first_account;
        if self.state == State::Restored
            && accounts
                .iter()
                .any(|held| held.pending && held.name == *first)
        {
            return Err(say(format_args!(
                "the restore runs as {first}, which the running system no longer publishes; the \
                 backup in backups/{} cannot be put back here",
                self.new.digest
            )));
        }
        // A boot that must come first empties /run.
        if !accounts.iter().any(|account| account.pending) {
            store::runtime_directories(places, &tree, &accounts)?;
        }
        store::state_directories(places, self.name, &tree, &accounts, false)?;
        let table = store::render(places, self.name, Some(&self.new.digest))?;
        let (candidate, passwd) = store::candidate(places, &tree, &accounts, &table)?;
        host.tool(&[
            SVC,
            "check",
            "-f",
            "/etc/td-svc.conf",
            "--bundles",
            candidate.to_str().ok_or("staging path is not UTF-8")?,
            "--passwd",
            passwd.to_str().ok_or("staging path is not UTF-8")?,
        ])
        .map_err(|error| say(format_args!("td-svc refuses the bundle: {error}")))?;
        Ok((accounts, table))
    }

    /// Remove the tree nothing came to use, and a backup made for it.
    fn prune_new(&self) -> Result<()> {
        store::prune(self.service, &[self.old_digest(), self.previous]).and(self.drop_stale())
    }

    /// Remove a backup of the state the old bundle serves. It has run since
    /// that was made, so restoring it would lose what was written.
    fn drop_stale(&self) -> Result<()> {
        self.old_digest()
            .map_or(Ok(()), |old| store::drop_backup(self.service, old))
    }

    /// The account rows as the old bundle needs them.
    fn old_accounts(&self, host: &mut impl Host) -> Result<Vec<Account>> {
        match self.old {
            Some(old) => record_accounts(host, &store::tree(self.service, &old.digest)?),
            None => host
                .tool(&[FIRSTBOOT, "drop-service-accounts", self.name])
                .map(|_| Vec::new()),
        }
    }

    /// Those, and the state directories' owners and modes.
    fn old_rows(&self, host: &mut impl Host, places: &Places) -> Result<()> {
        let accounts = self.old_accounts(host)?;
        let Some(old) = self.old else { return Ok(()) };
        let tree = store::tree(self.service, &old.digest)?;
        store::state_directories(places, self.name, &tree, &accounts, true)
    }

    /// Back up the state the new bundle will migrate.
    fn back_up(&self, host: &mut impl Host, places: &Places) -> Result<()> {
        let (State::BackedUp, Some(old)) = (self.state, self.old) else {
            return Ok(());
        };
        let command = old.backup.as_ref().ok_or("the bundle has no backup")?;
        host.note(
            "backing up",
            &say(format_args!("service {}\nbundle {}", self.name, old.digest)),
        )?;
        let uid = store::published_uid(places, &old.first_account)?;
        let directory = store::fresh_backup(places, self.service, &old.digest, uid)?;
        let limit = Duration::from_secs(old.install_timeout.into());
        if let Err(error) = host.state_tool(command, &directory, limit) {
            store::remove_tree(&directory)?;
            return Err(say(format_args!("backup: {error}")));
        }
        Ok(())
    }

    /// Replace the state by the backup made for the new bundle.
    fn put_back(&self, host: &mut impl Host, reached: &mut Reached) -> Result<()> {
        let command = self
            .new
            .restore
            .as_ref()
            .ok_or("the bundle has no restore")?;
        host.note(
            "restoring state",
            &say(format_args!(
                "service {}\nbundle {}",
                self.name, self.new.digest
            )),
        )?;
        let directory = store::backup_path(self.service, &self.new.digest)?;
        let limit = Duration::from_secs(self.new.install_timeout.into());
        store::select(self.service, true, &self.new.digest, self.old_digest())?;
        // From here on the state may not be the current bundle's.
        *reached = Reached::Moved;
        host.state_tool(command, &directory, limit)
    }

    fn switch(&self, places: &Places, table: &str) -> Result<()> {
        store::select(self.service, true, &self.new.digest, self.old_digest())?;
        store::point(self.service, store::PREVIOUS, self.old_digest())?;
        store::point(self.service, store::CURRENT, Some(&self.new.digest))?;
        store::publish_table(places, table)
    }

    fn commit(&self) -> Result<()> {
        let old = self.old_digest();
        let selected = store::select(self.service, false, &self.new.digest, old);
        // Until here an older backup may still be the one to go back to.
        let backups = match (self.state, old) {
            (State::BackedUp, Some(old)) => store::keep_backup(self.service, old),
            _ => Ok(()),
        };
        let pruned = store::prune(self.service, &[Some(&self.new.digest), old]);
        selected.and(backups).and(pruned)
    }

    /// Put the old bundle back and start it.
    fn go_back(&self, host: &mut impl Host, places: &Places) -> Result<()> {
        // Every step is tried: neither the record of a phase nor a unit that
        // will not stop must keep the pointers and the table on the bundle
        // that failed.
        let _ = host.note(
            "restoring",
            &say(format_args!(
                "service {}\nbundle {}",
                self.name,
                self.old_digest().unwrap_or("none")
            )),
        );
        let stopped = stop(host, [Some(self.new), self.old]);
        let rows = self.old_rows(host, places);
        let (served, previous) = self.point_back(places);
        served?;
        // What failed may be services-prepare, which every service's units
        // require. It runs on the table that is back.
        let prepared = prepare_runtime(host);
        let started = match self.old {
            Some(old) => prepared
                .and_then(|()| host.tool(&[SVC, "reload"]))
                .and_then(|_| start(host, old)),
            None => host.tool(&[SVC, "reload"]).and(prepared),
        };
        // A restart must find the change unfinished until it is undone.
        let undone = started.is_ok() && (self.old.is_some() || stopped.is_ok());
        let selected = match self.old_digest() {
            _ if !undone => Ok(()),
            Some(old) => store::select(self.service, false, old, self.previous),
            None => store::unselect(self.service),
        };
        let pruned = self.prune_new();
        let back = stopped.and(rows).and(previous).and(started);
        back.and(selected).and(pruned)
    }

    /// The pointers and the table as they were before the switch, each tried
    /// though another fails: whether the old bundle is served again, and
    /// whether `previous` is what it was.
    fn point_back(&self, places: &Places) -> (Result<()>, Result<()>) {
        let current = store::point(self.service, store::CURRENT, self.old_digest());
        let previous = store::point(self.service, store::PREVIOUS, self.previous);
        let table = store::render(places, self.name, self.old_digest())
            .and_then(|table| store::publish_table(places, &table));
        (current.and(table), previous)
    }
}

fn record_accounts(host: &mut impl Host, tree: &Path) -> Result<Vec<Account>> {
    let manifest = at(&ADMISSION, tree, bundle::MANIFEST)?;
    let report = host.tool(&[
        FIRSTBOOT,
        "record-service-accounts",
        manifest.to_str().ok_or("bundle path is not UTF-8")?,
    ])?;
    store::accounts(&report)
}

/// Remove `name`'s units and bundles, and keep its state, config, backups
/// and UIDs. `current` goes last, so that one that failed can be repeated.
fn remove(host: &mut impl Host, places: &Places, name: &str) -> Result<()> {
    let service = places.service(name)?;
    let held = Pointers::read(&service)?;
    let Some(current) = &held.current else {
        return Err(say(format_args!("{name} is not installed")));
    };
    let detail = say(format_args!("service {name}\nbundle {current}"));
    host.begin()?;
    host.note("stopping", &detail)?;
    let current = store::load(places, name, current)?;
    let previous = held
        .previous
        .as_deref()
        .and_then(|digest| store::load(places, name, digest).ok());
    stop(host, [Some(&current), previous.as_ref()])?;
    store::publish_table(places, &store::render(places, name, None)?)?;
    // A table another service breaks must not keep this one installed: its
    // units are stopped, and the next boot does not know them.
    let reloaded = host.tool(&[SVC, "reload"]);
    host.tool(&[FIRSTBOOT, "drop-service-accounts", name])?;
    store::point(&service, store::PREVIOUS, None)?;
    store::unselect(&service)?;
    store::point(&service, store::CURRENT, None)?;
    store::prune(&service, &[])?;
    let mut detail = make(format_args!(
        "{detail}\ncommit {}\nkept config, state, backups, homes and UIDs\n",
        current.commit
    ))?;
    if let Err(error) = reloaded {
        append(
            &mut detail,
            format_args!("td-svc did not reload: {error}\n"),
        )?;
    }
    host.note("removed", &detail)
}

/// `unit`'s state and pid in `td-svc status` output, none when td-svc does
/// not know it.
fn unit_state<'a>(status: &'a str, unit: &str) -> Option<(&'a str, &'a str)> {
    status.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next() == Some(unit))
            .then(|| (words.next().unwrap_or("?"), words.next().unwrap_or("?")))
    })
}

fn status(host: &mut impl Host) -> Result<String> {
    host.tool(&[SVC, "status"])
}

/// Stop every unit of `bundles` td-svc knows, dependents first, and wait
/// until each has.
fn stop(host: &mut impl Host, bundles: [Option<&Bundle>; 2]) -> Result<()> {
    let [first, second] = bundles.map(|bundle| bundle.map_or(&[][..], |bundle| &bundle.units));
    let units = || {
        let more = second.iter().filter(|unit| !first.contains(unit));
        first.iter().rev().chain(more.rev())
    };
    let known = status(host)?;
    for unit in units() {
        if unit_state(&known, unit).is_some() {
            host.tool(&[SVC, "stop", unit])?;
        }
    }
    let seconds = bundles
        .iter()
        .flatten()
        .map(|bundle| bundle.stop_timeout)
        .fold(0, u32::max);
    let end = host
        .now()
        .saturating_add(Duration::from_secs(seconds.into()));
    loop {
        let now = status(host)?;
        let running = units().find_map(|unit| match unit_state(&now, unit) {
            None | Some(("stopped", _)) => None,
            Some((state, _)) => Some((unit, state)),
        });
        match running {
            None => return Ok(()),
            Some((unit, state)) if host.now() >= end => {
                return Err(say(format_args!(
                    "{unit} is still {state} {seconds} seconds after its stop"
                )))
            }
            Some(_) => host.pause(POLL),
        }
    }
}

/// Whether td-svc runs none of `bundle`'s units: it knows none, or holds
/// each to its stop.
fn at_rest(host: &mut impl Host, bundle: &Bundle) -> bool {
    status(host).is_ok_and(|now| {
        bundle
            .units
            .iter()
            .all(|unit| matches!(unit_state(&now, unit), None | Some(("stopped", _))))
    })
}

/// Have td-svc make the runtime directories of the published table, which
/// its reload needs.
fn prepare_runtime(host: &mut impl Host) -> Result<()> {
    host.tool(&[SVC, "restart", bundle::SERVICES_PREPARE])?;
    let end = host.now().saturating_add(PREPARE);
    loop {
        let now = status(host)?;
        match unit_state(&now, bundle::SERVICES_PREPARE) {
            Some(("ready", _)) => return Ok(()),
            Some((state @ ("failed" | "held" | "skipped" | "stopped"), _)) => {
                return Err(say(format_args!(
                    "{} is {state}; see /var/log/svc",
                    bundle::SERVICES_PREPARE
                )))
            }
            None => {
                return Err(say(format_args!(
                    "this image runs no {}",
                    bundle::SERVICES_PREPARE
                )))
            }
            Some(_) if host.now() >= end => {
                return Err(say(format_args!(
                    "{} did not finish in time",
                    bundle::SERVICES_PREPARE
                )))
            }
            Some(_) => host.pause(POLL),
        }
    }
}

/// Start the units of `bundle` the reload left down, and wait until each is
/// ready and stays so. One that waits for a config file no one has put there
/// stays skipped, as declared.
fn start(host: &mut impl Host, bundle: &Bundle) -> Result<()> {
    let end = host
        .now()
        .saturating_add(Duration::from_secs(bundle.install_timeout.into()));
    for unit in &bundle.units {
        // A unit that kept its name keeps the stop it was given, and td-svc
        // may fail one that needs it at any moment until it is started. So
        // each is asked after the units it depends on, by its state then.
        match unit_state(&status(host)?, unit) {
            Some(("stopping", _)) => {
                // It starts when its stop is over. Until then td-svc fails
                // whatever needs it.
                host.tool(&[SVC, "start", unit])?;
                while matches!(unit_state(&status(host)?, unit), Some(("stopping", _))) {
                    if host.now() >= end {
                        return Err(say(format_args!(
                            "{unit} is still stopping after {} seconds",
                            bundle.install_timeout
                        )));
                    }
                    host.pause(POLL);
                }
            }
            Some(("stopped" | "failed" | "held" | "skipped", _)) => {
                host.tool(&[SVC, "start", unit])?;
            }
            _ => {}
        }
    }
    let mut settled: Option<(Duration, String)> = None;
    loop {
        let now = status(host)?;
        let mut waiting = None;
        for unit in &bundle.units {
            match unit_state(&now, unit) {
                Some(("ready", _)) => {}
                Some(("skipped", _)) if bundle.waits(unit)? => {}
                Some((state @ ("failed" | "held" | "skipped" | "stopped"), _)) => {
                    return Err(say(format_args!("{unit} is {state}; see service-logs")))
                }
                Some((state, _)) => waiting = waiting.or(Some((unit, state))),
                None => {
                    return Err(say(format_args!(
                        "td-svc does not know {unit} after its reload"
                    )))
                }
            }
        }
        let time = host.now();
        if waiting.is_none() {
            // The same processes, still ready.
            let same = settled.as_ref().filter(|(_, then)| {
                bundle
                    .units
                    .iter()
                    .all(|unit| unit_state(then, unit) == unit_state(&now, unit))
            });
            match same {
                Some((since, _)) if time.saturating_sub(*since) >= SETTLE => return Ok(()),
                Some(_) => {}
                None => settled = Some((time, now)),
            }
        } else {
            settled = None;
            if let (true, Some((unit, state))) = (time >= end, waiting) {
                return Err(say(format_args!(
                    "{unit} is still {state} after {} seconds",
                    bundle.install_timeout
                )));
            }
        }
        // A daemon that keeps restarting between polls never settles.
        if time >= end.saturating_add(SETTLE).saturating_add(SETTLE) {
            return Err(say(format_args!(
                "the units did not stay ready within {} seconds",
                bundle.install_timeout
            )));
        }
        host.pause(POLL);
    }
}

/// The report of `service-status`: `units` is td-svc's own status.
fn report(
    places: &Places,
    only: Option<&str>,
    units: &str,
    running: &dyn Fn(&str) -> bool,
) -> Result<String> {
    let mut out = String::new();
    for name in store::services(places)? {
        if only.is_some_and(|only| only != name) {
            continue;
        }
        let service = places.service(&name)?;
        let held = Pointers::read(&service)?;
        // A job may begin or end around the look at its record.
        let ran = running(&name);
        let unfinished = store::unfinished(&service)?;
        let runs = ran || running(&name);
        // Not installed: removed, or only configured.
        if held == Pointers::default() && unfinished.is_none() {
            continue;
        }
        append(&mut out, format_args!("{name}\n"))?;
        if let Some(line) = unfinished {
            let how = if runs { "in progress" } else { "interrupted" };
            append(&mut out, format_args!("  {how}: {line}\n"))?;
        }
        for (label, digest) in [("current", &held.current), ("previous", &held.previous)] {
            let Some(digest) = digest else {
                append(&mut out, format_args!("  {label} none\n"))?;
                continue;
            };
            let short = digest.get(..12).unwrap_or(digest);
            match store::load(places, &name, digest) {
                Ok(bundle) => {
                    append(
                        &mut out,
                        format_args!(
                            "  {label} {short} commit {} state-version {}\n",
                            bundle.commit, bundle.state_version
                        ),
                    )?;
                    if label == "current" {
                        for unit in &bundle.units {
                            let (state, _) = unit_state(units, unit).unwrap_or(("unknown", ""));
                            append(&mut out, format_args!("  unit {unit} {state}\n"))?;
                        }
                    }
                }
                Err(error) => append(&mut out, format_args!("  {label} {short} {error}\n"))?,
            }
        }
    }
    if out.is_empty() {
        return match only {
            Some(name) => Err(say(format_args!("{name} is not installed"))),
            None => make(format_args!("No service is installed.\n")),
        };
    }
    Ok(out)
}

/// `report` beside what running `td-svc status` came to: whether it
/// succeeded, and its answer or its error.
fn described(
    places: &Places,
    only: Option<&str>,
    (known, status): (bool, String),
    running: &dyn Fn(&str) -> bool,
) -> Result<String> {
    let mut text = report(places, only, if known { &status } else { "" }, running)?;
    if !known {
        append(
            &mut text,
            format_args!("td-svc status failed: {}\n", status.trim_end()),
        )?;
    }
    Ok(text)
}

/// The path of `unit`'s log, a unit of one of `name`'s bundles.
fn log_path(places: &Places, name: &str, unit: &str) -> Result<std::path::PathBuf> {
    let held = Pointers::read(&places.service(name)?)?;
    for digest in [&held.current, &held.previous].into_iter().flatten() {
        if store::load(places, name, digest)?
            .units
            .iter()
            .any(|held| held == unit)
        {
            return at(&ADMISSION, &places.logs, &make(format_args!("{unit}.log"))?);
        }
    }
    Err(say(format_args!("{name} has no unit {unit}")))
}

/// The newest bytes of the log at `path`, as many as `logs` returns.
fn newest(path: &Path) -> Result<String> {
    if !present(path)? {
        return make(format_args!("No log yet.\n"));
    }
    let mut file = io(
        OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | O_NONBLOCK)
            .open(path),
        "open the unit's log",
    )?;
    let metadata = io(file.metadata(), "inspect the unit's log")?;
    if !metadata.is_file() {
        return Err("the unit's log is not a regular file".into());
    }
    let from = metadata.len().saturating_sub(super::LOG_TAIL);
    io(file.seek(SeekFrom::Start(from)), "seek the unit's log")?;
    let mut bytes = Vec::new();
    io(
        file.take(super::LOG_TAIL).read_to_end(&mut bytes),
        "read the unit's log",
    )?;
    let mut text = String::new();
    for chunk in bytes.utf8_chunks() {
        append(&mut text, format_args!("{}", chunk.valid()))?;
        if !chunk.invalid().is_empty() {
            append(&mut text, format_args!("{}", char::REPLACEMENT_CHARACTER))?;
        }
    }
    Ok(text)
}

/// Answer a verb that only reads, without a job; none for any other.
/// `running` says whether a job on that service runs now.
pub(super) fn answer(
    request: &super::Request<'_>,
    running: &dyn Fn(&str) -> bool,
) -> Option<Result<String>> {
    let super::Request::Service(verb) = request else {
        return None;
    };
    let places = Places::live();
    match *verb {
        Verb::Status { name } => Some(
            run_tool(&[SVC, "status"]).and_then(|status| described(&places, name, status, running)),
        ),
        Verb::Logs { name, unit } => {
            Some(log_path(&places, name, unit).and_then(|path| newest(&path)))
        }
        _ => None,
    }
}

/// The services an interrupted job left between two bundles, one line each.
fn interrupted(places: &Places) -> Result<String> {
    let mut lines = String::new();
    for name in store::services(places)? {
        if let Some(line) = store::unfinished(&places.service(&name)?)? {
            append(
                &mut lines,
                format_args!(
                    "service {name} interrupted: {line}; its pointers are as the job left them\n"
                ),
            )?;
        }
    }
    Ok(lines)
}

/// The status td-admin starts with, and any service an interrupted job left
/// between two bundles, named once.
pub(super) fn recovered(mut text: String) -> String {
    let added = interrupted(&Places::live()).and_then(|lines| {
        for line in lines.lines() {
            if !text.lines().any(|held| held == line) {
                append(&mut text, format_args!("{line}\n"))?;
            }
        }
        Ok(())
    });
    if let Err(error) = added {
        eprintln!("td-admin: inspect installed services: {error}");
    }
    text
}

/// The contained half of `Host::state_tool`.
pub(super) fn state_child(argv: &[&str]) -> Result<()> {
    super::join_group(OPERATION_GROUP)?;
    io(
        Err(fixed(bundle::LOGIN).args(state_command(argv)?).exec()),
        "start the bundle's state command",
    )
}

/// td-login's arguments in `argv`, the command line `store::load` made to run
/// a program as a service account.
fn state_command<'a, 'b>(argv: &'a [&'b str]) -> Result<&'a [&'b str]> {
    match argv {
        [bundle::LOGIN, args @ ..]
            if matches!(
                args.first(),
                Some(&(bundle::EXEC_AS | bundle::EXEC_SERVICE_AS))
            ) =>
        {
            Ok(args)
        }
        _ => Err("not a service account's command".into()),
    }
}

/// Run `argv` to its end: whether it succeeded, and what it printed.
fn run_tool(argv: &[&str]) -> Result<(bool, String)> {
    let (program, args) = argv.split_first().ok_or("no program to run")?;
    let output = io(fixed(program).args(args).output(), "run an image tool")?;
    let mut text = String::from_utf8(output.stdout)
        .map_err(|_| say(format_args!("{program} printed bytes that are not UTF-8")))?;
    if !output.status.success() {
        let error = std::str::from_utf8(&output.stderr).unwrap_or("(not UTF-8)");
        append(&mut text, format_args!("{error}"))?;
        if text.trim().is_empty() {
            append(&mut text, format_args!("{program}: {}", output.status))?;
        }
    }
    Ok((output.status.success(), text))
}

/// The machine a job runs on.
struct Machine<'a> {
    shared: &'a Shared,
    log: &'a File,
    started: Instant,
}

impl Machine<'_> {
    fn log(&self, args: std::fmt::Arguments<'_>) {
        // The log is a record of the job, never a reason to fail it.
        let mut log = self.log;
        let _ = log.write_fmt(args);
    }
}

impl Host for Machine<'_> {
    fn tool(&mut self, argv: &[&str]) -> Result<String> {
        let (success, text) = run_tool(argv)?;
        // Every poll asks for the status; its answers are not the record.
        if !matches!(argv, [SVC, "status"]) || !success {
            self.log(format_args!("{:?}\n{text}", argv));
        }
        if success {
            Ok(text)
        } else {
            Err(say(format_args!("{}", text.trim_end())))
        }
    }

    fn state_tool(&mut self, argv: &[String], directory: &Path, limit: Duration) -> Result<()> {
        self.log(format_args!("{argv:?} {}\n", directory.display()));
        super::drain_group(OPERATION_GROUP)?;
        let mut child = super::spawn_contained(
            fixed("/bin/td-admin")
                .arg("service-state-child")
                .args(argv)
                .arg(directory)
                .stdout(Stdio::from(io(self.log.try_clone(), "retain job log")?))
                .stderr(Stdio::from(io(self.log.try_clone(), "retain job log")?)),
            OPERATION_GROUP,
        )?;
        let begun = Instant::now();
        let ended = loop {
            match io(child.try_wait(), "wait for the bundle's command") {
                Ok(None) if begun.elapsed() < limit => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Ok(None) => {
                    break Err(say(format_args!(
                        "it did not finish in {} seconds",
                        limit.as_secs()
                    )))
                }
                Ok(Some(status)) if status.success() => break Ok(()),
                Ok(Some(_)) => break Err("the bundle's command failed; see td-admin logs".into()),
                Err(error) => break Err(error),
            }
        };
        // As `wait_helper` ends: nothing it started outlives the step.
        let _ = child.kill();
        let _ = child.wait();
        super::drain_group(OPERATION_GROUP)?;
        ended
    }

    fn note(&mut self, phase: &str, detail: &str) -> Result<()> {
        self.log(format_args!("{phase}\n"));
        record(self.shared, phase, detail)
    }

    fn checkpoint(&mut self) -> Result<()> {
        super::cancelled(self.shared)
    }

    fn begin(&mut self) -> Result<()> {
        let mut job = self
            .shared
            .lock()
            .map_err(|_| "admin state lock poisoned")?;
        if job.cancel {
            return Err("cancelled before installation".into());
        }
        job.installing = true;
        Ok(())
    }

    fn reboot(&mut self) -> Result<()> {
        super::operation(&["reboot-child"])
    }

    fn image_tool(&self, path: &str) -> bool {
        fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }

    fn pause(&mut self, time: Duration) {
        std::thread::sleep(time);
    }

    fn now(&self) -> Duration {
        self.started.elapsed()
    }
}

/// Run `job` on this machine, on the job's own thread.
pub(super) fn run(job: Job, shared: &Shared, log: &File) -> Result<()> {
    job.run(
        &mut Machine {
            shared,
            log,
            started: Instant::now(),
        },
        &Places::live(),
    )
}

#[cfg(test)]
#[path = "tests/services.rs"]
mod tests;
