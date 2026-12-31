//! `td-mail --compare OLD NEW`: whether all mail of one account is in
//! another, and the same. Both servers are asked as any mail client asks
//! them, so what is found owes nothing to the program that moved the mail.
//! README.md, "Comparing two accounts", says what is compared.

mod notes;
mod read;
mod report;
#[cfg(test)]
mod tests;

use crate::config::Config;
use crate::jmap::client::{JmapClient, JmapError};
use crate::jmap::types::Mailbox;
use std::fmt::{self, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use td_alloc::Alloc;
use td_json::Json;

const ALLOC: Alloc = Alloc::UNLIMITED;

pub const USAGE: &str =
    "Usage: td-mail --compare OLD NEW [--read-all] [--switched] [--config=PATH]";

/// What a server or a sender wrote, without what a terminal would obey.
struct Plain<T>(T);

impl<T: fmt::Display> fmt::Display for Plain<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct Through<'a, 'b>(&'a mut fmt::Formatter<'b>);
        impl fmt::Write for Through<'_, '_> {
            fn write_str(&mut self, text: &str) -> fmt::Result {
                text.chars().try_for_each(|c| {
                    let turns = matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
                    self.0.write_char(if c.is_control() || turns { '?' } else { c })
                })
            }
        }
        write!(Through(f), "{}", self.0)
    }
}

/// Why a question has no answer. The text is a server's too, and [`Plain`].
#[derive(Debug)]
enum Trouble {
    /// The server or the way to it fails: it may answer later.
    Away(String),
    /// The server is there, and refuses this one question.
    Refused(String),
    /// No further question would do better.
    Ends(String),
}

impl From<td_alloc::Error> for Trouble {
    fn from(_: td_alloc::Error) -> Self {
        // Without memory for a message there is none for its text either.
        Self::Ends(String::new())
    }
}

impl From<JmapError> for Trouble {
    fn from(error: JmapError) -> Self {
        let text = format_args!("{}", Plain(&error));
        let text = td_alloc::format_in(&ALLOC, text).unwrap_or_default();
        match error {
            JmapError::Status { status, .. } => match status {
                401 | 403 => Self::Ends(text),
                408 | 429 | 500.. => Self::Away(text),
                _ => Self::Refused(text),
            },
            JmapError::Http(_) => Self::Away(text),
            JmapError::Api(_) => Self::Refused(text),
            JmapError::Memory
            | JmapError::PictureOrigin
            | JmapError::Parse(_)
            | JmapError::NoFetchService(_)
            | JmapError::Unsettled(_) => Self::Ends(text),
        }
    }
}

/// One of the two mail servers.
trait Server: Send {
    fn folders(&self) -> Result<Vec<Mailbox>, Trouble>;
    /// The ids from `position` on in the list of all messages, and what the
    /// messages with these ids are.
    fn page(&self, position: u64, limit: usize) -> Result<(Json, Json), Trouble>;
    /// The most messages that one page may ask for.
    fn page_limit(&self) -> usize;
    /// The message itself, as it was received.
    fn body(&self, blob: &str) -> Result<Vec<u8>, Trouble>;
}

impl Server for JmapClient {
    fn folders(&self) -> Result<Vec<Mailbox>, Trouble> {
        Ok(self.get_mailboxes()?)
    }

    fn page(&self, position: u64, limit: usize) -> Result<(Json, Json), Trouble> {
        Ok(self.list_messages(position, limit)?)
    }

    fn page_limit(&self) -> usize {
        self.objects_in_get()
    }

    fn body(&self, blob: &str) -> Result<Vec<u8>, Trouble> {
        Ok(self.download_blob(blob, "message.eml", "message/rfc822", None)?)
    }
}

/// How a wait is done, which a test does without the time.
type Wait<'a> = &'a (dyn Fn(Duration) + Sync);

#[derive(Debug, PartialEq, Eq)]
pub struct Request<'a> {
    old: &'a str,
    new: &'a str,
    read_all: bool,
    switched: bool,
}

impl<'a> Request<'a> {
    /// None if the arguments ask for something else.
    pub fn parse(args: &'a [String]) -> Option<Result<Self, &'static str>> {
        args.iter().any(|arg| arg == "--compare").then(|| {
            let (mut names, mut read_all, mut switched) = ([None; 2], false, false);
            for arg in args {
                match arg.as_str() {
                    "--compare" => {}
                    "--read-all" => read_all = true,
                    "--switched" => switched = true,
                    option if option.starts_with("--config=") => {}
                    option if option.starts_with('-') => return Err(USAGE),
                    name => {
                        *names.iter_mut().find(|slot| slot.is_none()).ok_or(USAGE)? = Some(name)
                    }
                }
            }
            match names {
                [Some(old), Some(new)] if old != new => Ok(Self {
                    old,
                    new,
                    read_all,
                    switched,
                }),
                _ => Err(USAGE),
            }
        })
    }
}

/// The exit status: 0 if nothing is unexplained, 2 if something is, and 1 if
/// the comparison did not come to its end.
pub fn run(request: &Request<'_>, config: &Config) -> i32 {
    let connected = |name: &str| {
        let account = config
            .accounts
            .iter()
            .find(|account| account.name == name)
            .ok_or("there is no such account in the configuration");
        let client = match account {
            Ok(account) => crate::connect_account(account)
                .map(|client| (client, account.well_known_url.as_str()))
                .map_err(|error| diagnostic!("{name}: {}", Plain(error))),
            Err(error) => {
                diagnostic!("{name}: {error}");
                Err(())
            }
        };
        client.ok()
    };
    let (Some((old, old_url)), Some((new, new_url))) =
        (connected(request.old), connected(request.new))
    else {
        return 1;
    };
    let directory = match request.read_all.then(notes::directory).transpose() {
        Ok(directory) => directory,
        Err(missing) => {
            diagnostic!("cannot note what was read: {missing}");
            return 1;
        }
    };
    let noted = |client: &JmapClient, url: &str| {
        let notes = directory.as_deref();
        let notes = notes.map(|at| notes::Notes::open(at, url, client.account_id()));
        notes.transpose()
    };
    let (old_notes, new_notes) = match (noted(&old, old_url), noted(&new, new_url)) {
        (Ok(old), Ok(new)) => (old, new),
        (Err(error), _) | (_, Err(error)) => {
            diagnostic!("cannot note what was read: {error}");
            return 1;
        }
    };
    let sides = [(request.old, old, old_notes), (request.new, new, new_notes)];
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    match compare(sides, request.switched, &std::thread::sleep, &mut out) {
        Ok(Some(true)) => 0,
        Ok(Some(false)) => 2,
        Ok(None) => 1,
        Err(error) => {
            diagnostic!("cannot write what was found: {error}");
            1
        }
    }
}

/// Reads both accounts at the same time and writes what is found. None if one
/// of them could not be read; else whether nothing is unexplained.
fn compare<'a, S: Server>(
    sides: [(&'a str, S, Option<notes::Notes>); 2],
    switched: bool,
    wait: Wait<'_>,
    out: &mut impl std::io::Write,
) -> std::io::Result<Option<bool>> {
    let stop = AtomicBool::new(false);
    let read = |(name, server, notes): (&'a str, S, Option<notes::Notes>)| {
        let account = read::account(name, &server, notes, wait, &stop);
        if account.is_none() {
            stop.store(true, Ordering::Relaxed);
        }
        account
    };
    let [old, new] = sides;
    let (old, new) = std::thread::scope(|scope| {
        let old = std::thread::Builder::new().spawn_scoped(scope, || read(old))?;
        let new = read(new);
        let old = std::thread::ScopedJoinHandle::join(old);
        std::io::Result::Ok((old.ok().flatten(), new))
    })?;
    let (Some(old), Some(new)) = (old, new) else {
        return Ok(None);
    };
    let clean = report::write(&old, &new, switched, out)?;
    // What was read is noted only to go on after an interruption: another
    // comparison reads everything anew.
    if old.unread() + new.unread() == 0 {
        for account in [old, new] {
            if let Some(notes) = account.notes {
                notes.remove();
            }
        }
    }
    Ok(Some(clean))
}
