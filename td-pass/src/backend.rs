//! The vault's thread: it alone holds td-secret's standalone `Host`, the
//! unlocked `Vault` and the enrolled keys' credentials, and serves the
//! window's commands in order. `Host` here (td-secret's `HostEvents`)
//! watches the host's lock and sleep from a thread of its own and keeps
//! the sleep delays for the window, which holds no vault. A token operation blocks this thread, not
//! the window; its prompts travel to the window and wait for the answer
//! with the operation's number. The window abandons an operation through
//! `Client::cancel`, which cancels its token session and declines the
//! prompt it may be waiting on.

use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

pub use pass::Trusted;
use td_secret::pass;

use crate::plain::{Bytes, Text};
use crate::protocol::{
    Answer, Ask, Change, Command, EntryId, Failure, HostEvent, Item, KeyKind, KeyLabel, Keys, Op,
    PinUse, Reply, Role,
};

/// Standalone mode holds security keys only.
const STANDALONE_COMPUTER: &str = "this computer's TPM holds a notebook key only on td";

#[cfg(feature = "test-vault")]
mod fixture;

// The window offers no copy larger than td-secret reads, and a store
// is read to td-secret's bounds.
const _: () = assert!(crate::protocol::MAX_COPY == pass::MAX_COPY);
const _: () = assert!(crate::protocol::MAX_ENTRIES == pass::MAX_ENTRIES);
const _: () = assert!(crate::protocol::MAX_TITLE == pass::MAX_TITLE);
const _: () = assert!(crate::protocol::MAX_BODY == pass::MAX_BODY);
// The window counts down to the limit the vault service enforces.
const _: () = assert!(crate::protocol::SESSION_MINUTES * 60 == trusted::SESSION_TIME.as_secs());

struct Job {
    command: Command,
    cancel: pass::Cancel,
}

/// The window's end of the vault's thread. Dropping it ends the thread,
/// and the vault with it.
pub struct Client {
    jobs: Sender<Job>,
    answers: Sender<(Op, Answer)>,
    replies: Receiver<Reply>,
    current: Option<(Op, pass::Cancel)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

mod trusted;

pub fn start(trusted: Option<pass::Trusted>) -> Result<Client, String> {
    let (jobs, job_rx) = mpsc::channel();
    let (answers, answer_rx) = mpsc::channel();
    let (reply_tx, replies) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("vault".to_owned())
        .spawn(move || match trusted {
            Some(transport) => trusted::serve(transport, &job_rx, &answer_rx, &reply_tx),
            None => vault(&job_rx, &answer_rx, &reply_tx),
        })
        .map_err(|error| format!("td-pass cannot start its vault thread: {error}"))?;
    Ok(Client {
        jobs,
        answers,
        replies,
        current: None,
        thread: Some(thread),
    })
}

/// The keys td-secret creates a notebook with, as the person chose.
fn creation(backup: bool) -> pass::Creation {
    if backup {
        pass::Creation::PrimaryAndBackup
    } else {
        pass::Creation::PrimaryOnly
    }
}

impl Client {
    pub fn send(&mut self, command: Command) {
        let cancel = pass::Cancel::new();
        if let Command::Create { op, .. }
        | Command::Unlock { op, .. }
        | Command::BindMail { op, .. }
        | Command::Apply { op, .. }
        | Command::AddKey { op, .. }
        | Command::ReplaceKeys { op, .. }
        | Command::Export { op, .. }
        | Command::ReadCopy { op, .. }
        | Command::Import { op, .. }
        | Command::ReadStore { op, .. }
        | Command::ImportStore { op, .. } = command
        {
            self.current = Some((op, cancel.clone()));
        }
        // A thread that is gone answers nothing; the window stays on what
        // it shows.
        let _ = self.jobs.send(Job { command, cancel });
    }

    pub fn answer(&self, op: Op, answer: Answer) {
        let _ = self.answers.send((op, answer));
    }

    /// Abandons the operation in flight, if any.
    pub fn cancel(&mut self) {
        if let Some((op, cancel)) = self.current.take() {
            cancel.cancel();
            self.answer(op, Answer::Decline);
        }
    }

    pub fn try_recv(&self) -> Option<Reply> {
        self.replies.try_recv().ok()
    }
}

/// The host's lock and sleep, as the window sees them. Watching starts
/// on a thread of its own, so a slow system bus never holds the window;
/// the delays sleep waits on are kept here until the window has locked.
pub struct Host {
    starting: Option<Receiver<Result<pass::HostEvents, String>>>,
    events: Option<pass::HostEvents>,
    /// Each delay and when it came: none is held past `DELAY_HOLD`, so a
    /// vault thread that never answers holds no later sleep.
    delays: Vec<(Instant, pass::SleepDelay)>,
    /// Told once: sleep went on without a delay.
    undelayed: bool,
    note: Option<HostEvent>,
}

/// Longer than logind lets a delay hold sleep by default (five
/// seconds); a host that allows more gets thirty.
const DELAY_HOLD: Duration = Duration::from_secs(30);

pub fn watch_host(trusted: bool) -> Host {
    if trusted {
        return Host {
            starting: None,
            events: None,
            delays: Vec::new(),
            undelayed: false,
            note: Some(HostEvent::Watched),
        };
    }
    let (started, starting) = mpsc::channel();
    // A thread that cannot start drops its sender, which reads as
    // unwatched on the first poll.
    let _ = std::thread::Builder::new()
        .name("host-watch".to_owned())
        .spawn(move || {
            let _ = started.send(watch());
        });
    Host {
        starting: Some(starting),
        events: None,
        delays: Vec::new(),
        undelayed: false,
        note: None,
    }
}

impl Host {
    /// The next thing the host did, without waiting.
    pub fn try_next(&mut self) -> Option<HostEvent> {
        self.delays.retain(|(at, _)| at.elapsed() < DELAY_HOLD);
        if let Some(note) = self.note.take() {
            return Some(note);
        }
        if let Some(starting) = &self.starting {
            let started = match starting.try_recv() {
                Ok(started) => started,
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    Err("td-pass could not start watching them".to_owned())
                }
            };
            self.starting = None;
            match started {
                Ok(events) => {
                    self.undelayed = !events.delays_sleep();
                    self.events = Some(events);
                    return Some(if self.undelayed {
                        HostEvent::Undelayed
                    } else {
                        HostEvent::Watched
                    });
                }
                Err(reason) => return Some(HostEvent::Unwatched(reason)),
            }
        }
        match self.events.as_mut()?.try_next()? {
            pass::HostEvent::Lock => Some(HostEvent::Lock),
            pass::HostEvent::Suspend(delay) => {
                if !delay.held() && !self.undelayed {
                    self.undelayed = true;
                    self.note = Some(HostEvent::Undelayed);
                }
                self.delays.push((Instant::now(), delay));
                Some(HostEvent::Suspend)
            }
            pass::HostEvent::Lost(reason) => {
                self.events = None;
                Some(HostEvent::Lost(reason))
            }
        }
    }

    /// The window has locked: sleep may go on.
    pub fn release(&mut self) {
        self.delays.clear();
    }
}

/// Closing the window ends the thread: the operation in flight is
/// cancelled, the channels close, and the thread drops the vault and the
/// host, whose token worker it stops, before the process exits.
impl Drop for Client {
    fn drop(&mut self) {
        self.cancel();
        let (jobs, _) = mpsc::channel();
        let (answers, _) = mpsc::channel();
        drop(std::mem::replace(&mut self.jobs, jobs));
        drop(std::mem::replace(&mut self.answers, answers));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(feature = "test-vault")]
use fixture::serve as vault;
#[cfg(not(feature = "test-vault"))]
use serve as vault;

#[cfg(not(feature = "test-vault"))]
fn watch() -> Result<pass::HostEvents, String> {
    pass::HostEvents::watch()
}
#[cfg(feature = "test-vault")]
use fixture::watch;

// The test vault serves in its place; kept compiled, with all it uses,
// so its build checks the same thread.
#[cfg_attr(feature = "test-vault", allow(dead_code))]
fn serve(jobs: &Receiver<Job>, answers: &Receiver<(Op, Answer)>, replies: &Sender<Reply>) {
    let mut host: Option<pass::Host> = None;
    let mut vault: Option<pass::Vault> = None;
    // The keys the locked view lists, and the unlocked notebook's: the
    // window names either by its place in the list it was given.
    let mut keys: Vec<pass::Key> = Vec::new();
    let mut enrolled: Vec<pass::Key> = Vec::new();
    // A copy read for import, and the keys it opens with.
    let mut copy: Option<(Vec<u8>, Vec<pass::Key>)> = None;
    // The swap the window last asked about, accepted only by `AcceptSwap`.
    let mut risk: Option<pass::SwapRisk> = None;
    // A password store read for import, by its read's number, until
    // imported or given up.
    let mut staged: Option<(Op, Staged)> = None;
    while let Ok(Job { command, cancel }) = jobs.recv() {
        let reply = match command {
            Command::Open => open(None, &mut host, &mut keys, &mut risk),
            Command::AcceptSwap => {
                let accepted = risk.take();
                open(accepted, &mut host, &mut keys, &mut risk)
            }
            Command::Create {
                op,
                primary,
                backup,
            } if primary == KeyKind::Computer || backup == Some(KeyKind::Computer) => {
                refused(op, STANDALONE_COMPUTER)
            }
            Command::Create { op, backup, .. } => {
                let mut asker = Asker {
                    op,
                    replies,
                    answers,
                };
                match host.as_mut() {
                    Some(host) => {
                        match host.create(creation(backup.is_some()), &mut asker, &cancel) {
                            Ok(created) => {
                                let entries = items(&created);
                                let keys = listing(&created, &mut enrolled);
                                vault = Some(created);
                                Reply::Unlocked { op, entries, keys }
                            }
                            Err(failure) => failed(op, &failure),
                        }
                    }
                    None => closed(op),
                }
            }
            Command::Unlock { op, key } => {
                let mut asker = Asker {
                    op,
                    replies,
                    answers,
                };
                match (host.as_mut(), keys.get(key)) {
                    (Some(host), Some(key)) => match host.unlock(key, &mut asker, &cancel) {
                        Ok(unlocked) => {
                            let entries = items(&unlocked);
                            let keys = listing(&unlocked, &mut enrolled);
                            vault = Some(unlocked);
                            Reply::Unlocked { op, entries, keys }
                        }
                        Err(failure) => failed(op, &failure),
                    },
                    _ => closed(op),
                }
            }
            Command::BindMail { op, .. } => {
                refused(op, "Mail bindings require the trusted td backend")
            }
            Command::Read { id } => match vault.as_ref().and_then(|vault| vault.entry(&id)) {
                Some(entry) => Reply::Entry {
                    id,
                    revision: entry.revision,
                    title: Text::new(entry.title.to_owned()),
                    body: Bytes::copy(entry.body),
                    password: Text::new(
                        String::from_utf8_lossy(entry.password.unwrap_or_default()).into_owned(),
                    ),
                },
                None => Reply::Missing { id },
            },
            // A save asks no token: the unlock authorized the session.
            Command::Apply { op, change } => match (host.as_mut(), vault.as_mut()) {
                (Some(host), Some(vault)) => match host.apply(vault, convert(change), &cancel) {
                    Ok(committed) => Reply::Committed {
                        op,
                        id: committed.id,
                        revision: committed.revision,
                    },
                    Err(failure) => failed(op, &failure),
                },
                _ => closed(op),
            },
            Command::AddKey {
                op,
                kind: KeyKind::Computer,
            }
            | Command::ReplaceKeys {
                op,
                kind: KeyKind::Computer,
                ..
            } => refused(op, STANDALONE_COMPUTER),
            Command::AddKey { op, .. } => {
                let mut asker = Asker {
                    op,
                    replies,
                    answers,
                };
                match (host.as_mut(), vault.as_mut()) {
                    (Some(host), Some(vault)) => match host.add_key(vault, &mut asker, &cancel) {
                        Ok(()) => Reply::Keys {
                            op,
                            keys: listing(vault, &mut enrolled),
                        },
                        Err(failure) => failed(op, &failure),
                    },
                    _ => closed(op),
                }
            }
            Command::ReplaceKeys { op, revoked, .. } => {
                let mut asker = Asker {
                    op,
                    replies,
                    answers,
                };
                let revoked: Option<Vec<pass::Key>> = revoked
                    .iter()
                    .map(|&index| enrolled.get(index).cloned())
                    .collect();
                match (host.as_mut(), vault.as_mut(), revoked) {
                    (Some(host), Some(vault), Some(revoked)) => {
                        match host.replace_keys(vault, &revoked, &mut asker, &cancel) {
                            Ok(()) => Reply::Keys {
                                op,
                                keys: listing(vault, &mut enrolled),
                            },
                            Err(failure) => failed(op, &failure),
                        }
                    }
                    (Some(_), Some(_), None) => refused(op, "that key is no longer listed"),
                    _ => closed(op),
                }
            }
            Command::Export { op, folder } => match vault.as_ref() {
                Some(vault) => match vault.export() {
                    Ok(bytes) => {
                        let name = format!("td-pass-notebook-r{}.tdpass", vault.revision());
                        match crate::files::write_copy(&folder, &name, &bytes) {
                            Ok(path) => Reply::Exported {
                                op,
                                path: path.display().to_string(),
                            },
                            Err(text) => refused(op, &text),
                        }
                    }
                    Err(failure) => failed(op, &failure),
                },
                None => closed(op),
            },
            Command::ReadCopy { op, path } => {
                copy = None;
                match crate::files::read_copy(&path, pass::MAX_COPY) {
                    Ok(bytes) => match pass::keys_of(&bytes) {
                        Ok(opens) => {
                            let keys = opens.iter().map(label).collect();
                            copy = Some((bytes, opens));
                            Reply::Copy { op, keys }
                        }
                        Err(failure) => failed(op, &failure),
                    },
                    Err(text) => refused(op, &text),
                }
            }
            Command::Import { op, key } => {
                let mut asker = Asker {
                    op,
                    replies,
                    answers,
                };
                let chosen = copy.as_ref().map(|(bytes, opens)| (bytes, opens.get(key)));
                match (host.as_mut(), chosen) {
                    (Some(host), Some((bytes, Some(key)))) => {
                        match host.import(bytes, key, &mut asker, &cancel) {
                            Ok(imported) => {
                                let entries = items(&imported);
                                let keys = listing(&imported, &mut enrolled);
                                vault = Some(imported);
                                copy = None;
                                Reply::Unlocked { op, entries, keys }
                            }
                            Err(failure) => failed(op, &failure),
                        }
                    }
                    (Some(_), Some((_, None))) => refused(op, "that key is no longer listed"),
                    (Some(_), None) => refused(op, "no copy is read for import"),
                    (None, _) => closed(op),
                }
            }
            Command::ReadStore { op, folder } => {
                staged = None;
                match vault.as_ref() {
                    Some(vault) => {
                        let mut progress = |done, total| {
                            let _ = replies.send(Reply::Reading { op, done, total });
                        };
                        let admit = |titles: &[&str]| room(vault.entries(), titles);
                        let stop = || cancel.cancelled();
                        let read = crate::store::read(&folder, &admit, &stop, &mut progress);
                        match read {
                            Ok(store) => {
                                let read = stage(vault.entries(), store);
                                let reply = Reply::Store {
                                    op,
                                    found: read.0.found.len(),
                                    held: read.1,
                                    skipped: read.2,
                                };
                                staged = Some((op, read.0));
                                reply
                            }
                            Err(crate::store::Stop::Cancelled) => cancelled(op),
                            Err(crate::store::Stop::Failed(text)) => refused(op, &text),
                        }
                    }
                    None => closed(op),
                }
            }
            Command::ImportStore { op, read, replace } => match (host.as_mut(), vault.as_mut()) {
                (Some(host), Some(vault)) => match staged.take() {
                    Some((staged_by, store))
                        if staged_by == read && store.held.len() == replace.len() =>
                    {
                        let (changes, counts) = changes(store, &replace);
                        match host.apply_all(vault, changes, &cancel) {
                            Ok(_) => Reply::Imported {
                                op,
                                entries: items(vault),
                                created: counts.0,
                                replaced: counts.1,
                                kept: counts.2,
                            },
                            Err(failure) => failed(op, &failure),
                        }
                    }
                    Some(_) => refused(op, "the answers do not match the store read"),
                    None => refused(op, "no password store is read for import"),
                },
                _ => closed(op),
            },
            // Nothing answers: the window has moved on. A later read's
            // store is not the one given up.
            Command::DropStore { op } => {
                if staged
                    .as_ref()
                    .is_some_and(|(staged_by, _)| *staged_by == op)
                {
                    staged = None;
                }
                continue;
            }
            Command::Lock => {
                vault = None;
                enrolled.clear();
                copy = None;
                staged = None;
                match host.as_ref().map(pass::Host::keys) {
                    Some(Ok(listed)) => Reply::Locked {
                        keys: labels(&mut keys, listed),
                    },
                    Some(Err(failure)) => Reply::Refused {
                        text: failure.to_string(),
                    },
                    None => Reply::Locked { keys: None },
                }
            }
        };
        // An answer that arrived after its operation ended is dropped
        // now, clearing any PIN it carried, rather than at the next prompt.
        while answers.try_recv().is_ok() {}
        if replies.send(reply).is_err() {
            break;
        }
    }
}

/// Opens the host, with the swap the person accepted, and lists its keys;
/// swap not yet accepted is kept here and named to the window.
fn open(
    accepted: Option<pass::SwapRisk>,
    host: &mut Option<pass::Host>,
    keys: &mut Vec<pass::Key>,
    risk: &mut Option<pass::SwapRisk>,
) -> Reply {
    let opened = pass::Host::open(accepted).and_then(|opening| match opening {
        pass::Opening::Opened(opened) => {
            let listed = opened.keys()?;
            Ok(Ok((opened, listed)))
        }
        pass::Opening::Swap(swap) => Ok(Err(swap)),
    });
    match opened {
        Ok(Ok((opened, listed))) => {
            *risk = None;
            *host = Some(opened);
            Reply::Opened {
                keys: labels(keys, listed),
            }
        }
        Ok(Err(swap)) => {
            let devices = swap.devices().to_vec();
            *risk = Some(swap);
            Reply::Swap { devices }
        }
        Err(failure) => Reply::Refused {
            text: failure.to_string(),
        },
    }
}

/// Keeps the credentials here and gives the window their labels.
fn labels(keys: &mut Vec<pass::Key>, listed: Option<Vec<pass::Key>>) -> Option<Vec<KeyLabel>> {
    *keys = listed?;
    Some(keys.iter().map(label).collect())
}

/// Keeps the unlocked notebook's credentials here and gives the window
/// their labels, with the one that authorizes adding a key.
fn listing(vault: &pass::Vault, enrolled: &mut Vec<pass::Key>) -> Keys {
    *enrolled = vault.keys();
    let using = vault.key();
    Keys {
        labels: enrolled.iter().map(label).collect(),
        using: enrolled.iter().position(|key| Some(key) == using.as_ref()),
    }
}

fn label(key: &pass::Key) -> KeyLabel {
    KeyLabel {
        role: role(key.role()),
        kind: match key.kind() {
            pass::KeyKind::SecurityKey => KeyKind::SecurityKey,
            pass::KeyKind::Computer => KeyKind::Computer,
        },
        fingerprint: key.fingerprint().to_string(),
    }
}

fn role(role: pass::KeyRole) -> Role {
    match role {
        pass::KeyRole::Primary => Role::Primary,
        pass::KeyRole::Backup => Role::Backup,
    }
}

/// A password store read for import: its entries, and of them those
/// whose title the notebook holds, each with that entry's identity and
/// the revision read.
struct Staged {
    found: Vec<crate::store::Found>,
    held: Vec<(usize, EntryId, u64)>,
}

/// Whether a notebook of the entries `own` has room for the titles of a
/// store not already its own, asked before any entry is decrypted.
fn room<'a>(own: impl Iterator<Item = pass::Summary<'a>>, titles: &[&str]) -> Result<(), String> {
    let held: std::collections::BTreeSet<&str> = own.map(|entry| entry.title).collect();
    let have = held.len();
    let new = titles
        .iter()
        .filter(|title| !held.contains(**title))
        .count();
    if have + new > pass::MAX_ENTRIES {
        return Err(format!(
            "the notebook holds {have} entries and the store brings {new} new ones, more \
             than its {}",
            pass::MAX_ENTRIES
        ));
    }
    Ok(())
}

/// Keeps `store` for import, naming to the window the titles a notebook of
/// the entries `own` already holds and the entries skipped.
fn stage<'a>(
    own: impl Iterator<Item = pass::Summary<'a>>,
    store: crate::store::Store,
) -> (Staged, Vec<Text>, Vec<(Text, &'static str)>) {
    let mut held = Vec::new();
    let mut titles = Vec::new();
    let own: std::collections::BTreeMap<&str, (EntryId, u64)> = own
        .map(|entry| (entry.title, (entry.id, entry.revision)))
        .collect();
    for (index, found) in store.found.iter().enumerate() {
        let title = found.title.as_str();
        if let Some((id, revision)) = own.get(title) {
            held.push((index, *id, *revision));
            titles.push(found.title.clone());
        }
    }
    let skipped = store
        .skipped
        .into_iter()
        .map(|skipped| (skipped.title, skipped.reason))
        .collect();
    let staged = Staged {
        found: store.found,
        held,
    };
    (staged, titles, skipped)
}

/// The changes importing `store` makes: a creation for each new title,
/// and for each held one an edit `replace` asks for, else nothing; with
/// how many are created, replaced and kept.
fn changes(store: Staged, replace: &[bool]) -> (Vec<pass::Change>, (usize, usize, usize)) {
    let mut changes = Vec::with_capacity(store.found.len());
    let mut counts = (0, 0, 0);
    let mut held = store.held.iter().zip(replace).peekable();
    for (index, found) in store.found.into_iter().enumerate() {
        let decided = held.next_if(|((at, ..), _)| *at == index);
        match decided {
            Some(((_, id, base), true)) => {
                counts.1 += 1;
                changes.push(pass::Change::Edit {
                    id: *id,
                    base: *base,
                    title: found.title.take(),
                    body: found.body.take(),
                });
            }
            // Kept: its text is cleared as it drops.
            Some((_, false)) => counts.2 += 1,
            None => {
                counts.0 += 1;
                changes.push(pass::Change::Create {
                    title: found.title.take(),
                    body: found.body.take(),
                });
            }
        }
    }
    (changes, counts)
}

fn items(vault: &pass::Vault) -> Vec<Item> {
    vault
        .entries()
        .map(|summary| Item {
            id: summary.id,
            revision: summary.revision,
            title: Text::new(summary.title.to_owned()),
        })
        .collect()
}

fn convert(change: Change) -> pass::Change {
    match change {
        Change::Credential {
            id,
            base,
            title,
            body,
            password,
        } => pass::Change::Credential {
            id,
            base,
            title: title.take(),
            body: body.map(Text::take),
            password: (!password.as_str().is_empty()).then(|| password.take()),
        },
        Change::Create { title, body } => pass::Change::Create {
            title: title.take(),
            body: body.take(),
        },
        Change::Edit {
            id,
            base,
            title,
            body,
        } => pass::Change::Edit {
            id,
            base,
            title: title.take(),
            body: body.take(),
        },
        Change::Rename { id, base, title } => pass::Change::Rename {
            id,
            base,
            title: title.take(),
        },
        Change::Delete { id, base } => pass::Change::Delete { id, base },
    }
}

fn failed(op: Op, failure: &pass::Failure) -> Reply {
    Reply::Failed {
        op,
        failure: Failure {
            text: failure.to_string(),
            stale: failure.stale(),
            uncertain: failure.uncertain(),
            cancelled: failure.cancelled(),
        },
    }
}

/// An operation the window cancelled before td-secret was asked.
fn cancelled(op: Op) -> Reply {
    Reply::Failed {
        op,
        failure: Failure {
            text: "cancelled".to_owned(),
            stale: false,
            uncertain: false,
            cancelled: true,
        },
    }
}

/// An operation that needs a vault this thread does not hold.
fn closed(op: Op) -> Reply {
    refused(op, "the notebook is not open")
}

fn refused(op: Op, text: &str) -> Reply {
    Reply::Failed {
        op,
        failure: Failure {
            text: text.to_owned(),
            stale: false,
            uncertain: false,
            cancelled: false,
        },
    }
}

/// The host authentication prompt over the window: each request goes to
/// the window, and the answer for this operation comes back; an answer
/// to an abandoned operation is dropped, clearing any PIN it carried.
struct Asker<'a> {
    op: Op,
    replies: &'a Sender<Reply>,
    answers: &'a Receiver<(Op, Answer)>,
}

impl Asker<'_> {
    fn ask(&mut self, request: pass::Request, pin: Option<PinUse>) -> Result<Answer, String> {
        let gone = || "the window is gone".to_owned();
        let ask = Ask {
            operation: request.operation,
            role: role(request.role),
            key: request.key.map(|key| key.to_string()),
            pin,
            computer: false,
        };
        self.replies
            .send(Reply::Ask { op: self.op, ask })
            .map_err(|_| gone())?;
        loop {
            let (op, answer) = self.answers.recv().map_err(|_| gone())?;
            if op == self.op {
                return Ok(answer);
            }
        }
    }
}

impl pass::Prompt for Asker<'_> {
    fn present(&mut self, request: pass::Request) -> Result<(), String> {
        match self.ask(request, None)? {
            Answer::Proceed => Ok(()),
            _ => Err("declined".to_owned()),
        }
    }

    fn pin(&mut self, request: pass::Request, purpose: pass::PinUse) -> Result<Box<[u8]>, String> {
        let purpose = match purpose {
            pass::PinUse::Authorize => PinUse::Authorize,
            pass::PinUse::Enroll => PinUse::Enroll,
            pass::PinUse::Proof => PinUse::Proof,
        };
        match self.ask(request, Some(purpose))? {
            Answer::Pin(pin) => Ok(pin.take()),
            _ => Err("declined".to_owned()),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use pass::Prompt;

    #[test]
    fn a_backup_is_enrolled_only_when_asked_for() {
        assert_eq!(creation(true), pass::Creation::PrimaryAndBackup);
        assert_eq!(creation(false), pass::Creation::PrimaryOnly);
    }

    /// The entries of a notebook, titled by `titles` and numbered in order.
    fn entries(titles: &[String]) -> impl Iterator<Item = pass::Summary<'_>> {
        titles.iter().zip(0u64..).map(|(title, n)| pass::Summary {
            id: u128::from(n).to_be_bytes(),
            revision: n + 1,
            title,
        })
    }

    #[test]
    fn a_store_has_room_up_to_the_bound_and_not_one_past_it() {
        let titles: Vec<String> = (0..=pass::MAX_ENTRIES).map(|n| format!("e{n}")).collect();
        let all: Vec<&str> = titles.iter().map(String::as_str).collect();
        // The store brings every title; those the notebook holds take no room.
        for held in [0, 1, pass::MAX_ENTRIES / 2, pass::MAX_ENTRIES] {
            let own = titles.get(..held).unwrap();
            let fits = all.get(..pass::MAX_ENTRIES).unwrap();
            assert_eq!(room(entries(own), fits), Ok(()));
            let refused = room(entries(own), &all).unwrap_err();
            assert!(
                refused.contains(&format!("holds {held} entries"))
                    && refused.contains(&format!("{} new ones", all.len() - held))
                    && refused.contains("than its 16384"),
                "{refused}"
            );
        }
    }

    #[test]
    fn held_titles_of_a_large_store_keep_their_own_identity_and_revision() {
        let titles: Vec<String> = (0..pass::MAX_ENTRIES).map(|n| format!("e{n}")).collect();
        // The store lists them backwards, every other one under a new title.
        let found = titles.iter().enumerate().rev().map(|(n, title)| {
            let title = if n % 2 == 0 {
                title.clone()
            } else {
                format!("new {n}")
            };
            crate::store::Found {
                title: Text::new(title),
                body: Text::new(String::new()),
            }
        });
        let store = crate::store::Store {
            found: found.collect(),
            skipped: Vec::new(),
        };
        let (staged, held, skipped) = stage(entries(&titles), store);
        assert_eq!(staged.found.len(), pass::MAX_ENTRIES);
        assert_eq!((held.len(), staged.held.len()), (8192, 8192));
        assert!(skipped.is_empty());
        for (title, (index, id, revision)) in held.iter().zip(&staged.held) {
            let n = pass::MAX_ENTRIES - 1 - index;
            assert_eq!(title.as_str(), format!("e{n}"));
            assert_eq!((*id, *revision), ((n as u128).to_be_bytes(), n as u64 + 1));
        }
    }

    fn request() -> pass::Request {
        pass::Request {
            operation: "unlock",
            role: pass::KeyRole::Primary,
            key: None,
        }
    }

    #[test]
    fn a_prompt_takes_only_its_own_operations_answer() {
        let (reply_tx, reply_rx) = mpsc::channel();
        let (answer_tx, answer_rx) = mpsc::channel();
        // A late PIN for an ended operation, then this one's answers.
        answer_tx
            .send((1, Answer::Pin(Bytes::copy(b"9999"))))
            .unwrap();
        answer_tx
            .send((2, Answer::Pin(Bytes::copy(b"1234"))))
            .unwrap();
        answer_tx.send((2, Answer::Decline)).unwrap();
        let mut asker = Asker {
            op: 2,
            replies: &reply_tx,
            answers: &answer_rx,
        };
        let pin = asker.pin(request(), pass::PinUse::Authorize).unwrap();
        assert_eq!(&*pin, b"1234");
        assert!(matches!(
            reply_rx.try_recv(),
            Ok(Reply::Ask {
                op: 2,
                ask: Ask {
                    pin: Some(PinUse::Authorize),
                    ..
                }
            })
        ));
        assert!(asker.present(request()).is_err());
        drop(answer_tx);
        assert!(asker.present(request()).is_err());
    }

    #[test]
    fn answers_left_after_a_job_are_dropped_with_it() {
        let (jobs, job_rx) = mpsc::channel();
        let (answers, answer_rx) = mpsc::channel();
        let (reply_tx, replies) = mpsc::channel();
        answers
            .send((3, Answer::Pin(Bytes::copy(b"1234"))))
            .unwrap();
        jobs.send(Job {
            command: Command::Read { id: [0; 16] },
            cancel: pass::Cancel::new(),
        })
        .unwrap();
        drop(jobs);
        serve(&job_rx, &answer_rx, &reply_tx);
        assert!(matches!(replies.try_recv(), Ok(Reply::Missing { .. })));
        assert!(answer_rx.try_recv().is_err());
    }

    #[test]
    fn key_commands_without_an_open_notebook_are_refused() {
        let (jobs, job_rx) = mpsc::channel();
        let (_answers, answer_rx) = mpsc::channel();
        let (reply_tx, replies) = mpsc::channel();
        for command in [
            Command::AddKey {
                op: 1,
                kind: KeyKind::SecurityKey,
            },
            Command::ReplaceKeys {
                op: 2,
                revoked: vec![0],
                kind: KeyKind::SecurityKey,
            },
        ] {
            jobs.send(Job {
                command,
                cancel: pass::Cancel::new(),
            })
            .unwrap();
        }
        drop(jobs);
        serve(&job_rx, &answer_rx, &reply_tx);
        for expected in 1..=2 {
            match replies.try_recv() {
                Ok(Reply::Failed { op, failure }) => {
                    assert_eq!(op, expected);
                    assert_eq!(failure.text, "the notebook is not open");
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn copies_that_cannot_be_read_and_writes_without_a_notebook_are_refused() {
        let (jobs, job_rx) = mpsc::channel();
        let (_answers, answer_rx) = mpsc::channel();
        let (reply_tx, replies) = mpsc::channel();
        // A regular file that is no vault, and one that is not there.
        let garbage = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"));
        for command in [
            Command::ReadCopy {
                op: 1,
                path: std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/absent")),
            },
            Command::ReadCopy {
                op: 2,
                path: garbage.clone(),
            },
            Command::Export {
                op: 3,
                folder: std::env::temp_dir(),
            },
            Command::Import { op: 4, key: 0 },
        ] {
            jobs.send(Job {
                command,
                cancel: pass::Cancel::new(),
            })
            .unwrap();
        }
        drop(jobs);
        serve(&job_rx, &answer_rx, &reply_tx);
        for expected in 1..=4 {
            match replies.try_recv() {
                Ok(Reply::Failed { op, failure }) => {
                    assert_eq!(op, expected);
                    match expected {
                        1 => assert!(failure.text.contains("absent"), "{}", failure.text),
                        // Read whole, then refused as no copy.
                        2 => assert!(!failure.text.contains("Cargo.toml"), "{}", failure.text),
                        _ => assert_eq!(failure.text, "the notebook is not open"),
                    }
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn store_commands_without_an_open_notebook_are_refused_and_drop_answers_nothing() {
        let (jobs, job_rx) = mpsc::channel();
        let (_answers, answer_rx) = mpsc::channel();
        let (reply_tx, replies) = mpsc::channel();
        for command in [
            Command::ReadStore {
                op: 1,
                folder: std::env::temp_dir(),
            },
            Command::DropStore { op: 1 },
            Command::ImportStore {
                op: 2,
                read: 1,
                replace: Vec::new(),
            },
        ] {
            jobs.send(Job {
                command,
                cancel: pass::Cancel::new(),
            })
            .unwrap();
        }
        drop(jobs);
        serve(&job_rx, &answer_rx, &reply_tx);
        for expected in 1..=2 {
            match replies.try_recv() {
                Ok(Reply::Failed { op, failure }) => {
                    assert_eq!(op, expected);
                    assert_eq!(failure.text, "the notebook is not open");
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(replies.try_recv().is_err());
    }

    fn found(title: &str) -> crate::store::Found {
        crate::store::Found {
            title: Text::new(title.to_owned()),
            body: Text::new(format!("{title} text")),
        }
    }

    #[test]
    fn an_import_creates_new_titles_and_replaces_only_those_answered_yes() {
        let staged = || Staged {
            found: vec![found("a"), found("b"), found("c"), found("d")],
            held: vec![(1, [1; 16], 3), (3, [3; 16], 1)],
        };
        let shape = |changes: &[pass::Change]| {
            changes
                .iter()
                .map(|change| match change {
                    pass::Change::Create { title, body } => {
                        format!("create {title} {body}")
                    }
                    pass::Change::Edit {
                        id,
                        base,
                        title,
                        body,
                    } => format!("edit {} {base} {title} {body}", id[0]),
                    _ => panic!("only creations and edits"),
                })
                .collect::<Vec<_>>()
        };
        let (made, counts) = changes(staged(), &[false, true]);
        assert_eq!(
            shape(&made),
            ["create a a text", "create c c text", "edit 3 1 d d text"]
        );
        assert_eq!(counts, (2, 1, 1));
        let (made, counts) = changes(staged(), &[true, false]);
        assert_eq!(
            shape(&made),
            ["create a a text", "edit 1 3 b b text", "create c c text"]
        );
        assert_eq!(counts, (2, 1, 1));
    }

    #[test]
    fn cancel_declines_the_operation_in_flight_once() {
        let (jobs, job_rx) = mpsc::channel();
        let (answers, answer_rx) = mpsc::channel();
        let (_reply_tx, replies) = mpsc::channel();
        let mut client = Client {
            jobs,
            answers,
            replies,
            current: None,
            thread: None,
        };
        client.send(Command::Read { id: [0; 16] });
        client.cancel();
        assert!(answer_rx.try_recv().is_err());
        client.send(Command::Unlock { op: 7, key: 0 });
        client.cancel();
        client.cancel();
        assert!(matches!(answer_rx.try_recv(), Ok((7, Answer::Decline))));
        assert!(answer_rx.try_recv().is_err());
        assert_eq!(job_rx.try_iter().count(), 2);
    }
}
