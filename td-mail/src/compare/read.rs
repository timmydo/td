//! One account as its server says it is: folders, messages, and with notes
//! the digest of each message.

use super::notes::{Notes, Sum};
use super::{Server, Trouble, Wait, ALLOC};
use crate::jmap::types::Mailbox;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use td_json::Json;
use td_primitives::sha::{Digest, Sha256};

/// The pauses while a server is away double from one second to this, nine
/// minutes in all. Then the command ends, and goes on when it is repeated.
const LONGEST: Duration = Duration::from_secs(256);
/// So often in succession the bytes of one message do not come before the
/// server is asked for something else, to tell which of them has failed; and
/// so often it may be the server, before the message is given up.
const TRIES: u32 = 3;
/// So often a list is read from its start, if it changes while it is read.
const LISTS: u32 = 3;
/// A list may become twice as long while it is read, and so many pages more.
const GROWS: u64 = 64;
const SAID_EVERY: Duration = Duration::from_secs(10);

/// A folder that a message names and the list of folders does not.
pub(super) const NOWHERE: usize = usize::MAX;

pub(super) struct Message {
    pub id: String,
    blob: String,
    /// To the millisecond, in the shortest way to write it.
    pub received: String,
    pub size: u64,
    /// Which of the account's folders, by their place in its list.
    pub folders: Vec<usize>,
    /// In order.
    pub flags: Vec<String>,
    /// Of its bytes; none if they were not asked for or did not come.
    pub sum: Option<Sum>,
    /// Why they did not come.
    pub why: String,
}

pub(super) struct Account<'a> {
    pub name: &'a str,
    pub folders: Vec<Mailbox>,
    pub messages: Vec<Message>,
    /// How many there are, as the server says.
    pub said: u64,
    /// There if the messages were read.
    pub notes: Option<Notes>,
}

impl Account<'_> {
    /// How many messages were to be read and could not.
    pub fn unread(&self) -> usize {
        let unread = self.messages.iter().filter(|message| message.sum.is_none());
        self.notes.as_ref().map_or(0, |_| unread.count())
    }
}

/// None, and said why, if it could not be read.
pub(super) fn account<'a>(
    name: &'a str,
    server: &impl Server,
    mut notes: Option<Notes>,
    wait: Wait<'_>,
    stop: &AtomicBool,
) -> Option<Account<'a>> {
    let asking = Asking { name, wait, stop };
    let ended = |error: Trouble| match error {
        Trouble::Ends(text) if text.is_empty() => diagnostic!("{name}: no memory for this"),
        Trouble::Away(text) | Trouble::Refused(text) | Trouble::Ends(text) => {
            diagnostic!("{name}: {text}");
        }
    };
    let (folders, mut messages, said) = asking.list(server).map_err(ended).ok()??;
    if let Some(notes) = &mut notes {
        let mut read = 0;
        let all = asking.sums(server, &mut messages, notes, &mut read);
        if !matches!(all, Ok(Some(()))) {
            if let Err(error) = all {
                ended(error);
            }
            diagnostic!(
                "{name}: {read} of {} messages are read. The same command goes on there",
                messages.len()
            );
            return None;
        }
    }
    Some(Account {
        name,
        folders,
        messages,
        said,
        notes,
    })
}

struct Asking<'a> {
    name: &'a str,
    wait: Wait<'a>,
    stop: &'a AtomicBool,
}

type List = (Vec<Mailbox>, Vec<Message>, u64);

/// What came of reading a list from its start.
enum Pass {
    /// The messages, and how many there are as the server says.
    Read(Vec<Message>, u64),
    /// It was not one list while it was read.
    Changed,
    Stopped,
}

impl Asking<'_> {
    /// Whether the other account could not be read, so that this one is not
    /// needed either.
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn patiently<T>(&self, ask: impl Fn() -> Result<T, Trouble>) -> Result<T, Trouble> {
        let mut pause = Duration::from_secs(1);
        loop {
            match ask() {
                Err(Trouble::Away(text)) if pause <= LONGEST && !self.stopped() => {
                    diagnostic!("{}: {text}: asking again in {pause:?}", self.name);
                    (self.wait)(pause);
                    pause *= 2;
                }
                answer => return answer,
            }
        }
    }

    fn list(&self, server: &impl Server) -> Result<Option<List>, Trouble> {
        for list in 1..=LISTS {
            let folders = self.patiently(|| server.folders())?;
            match self.messages(server, &folders)? {
                // One that is still not as long as is said is reported so.
                Pass::Read(messages, said) if list == LISTS || said == messages.len() as u64 => {
                    return Ok(Some((folders, messages, said)));
                }
                Pass::Stopped => return Ok(None),
                Pass::Read(..) | Pass::Changed => {
                    diagnostic!("{}: its list changed while it was read", self.name);
                }
            }
        }
        Err(Trouble::Ends(text(format_args!(
            "its list was another one each of {LISTS} times that it was read: \
             compare when less mail comes and goes"
        ))))
    }

    /// Each message that is there all the time while this asks is listed. The
    /// list has one order (by time, and among equals the server's own), a page
    /// is a piece of it without a gap, and each piece but the first has to
    /// hold a message that is known already. So nothing lies between them,
    /// whatever has come or gone and moved the rest.
    fn messages(&self, server: &impl Server, folders: &[Mailbox]) -> Result<Pass, Trouble> {
        // One that is known, and one behind it.
        let most = server.page_limit().max(2);
        let mut limit = most;
        // How many the last page gave, which may be fewer.
        let mut given = most;
        let places = Places::new(folders)?;
        let mut messages: Vec<Message> = Vec::new();
        // Where the last piece ended, and where the last one has to.
        let (mut end, mut last) = (0u64, None);
        let mut spoken = Instant::now();
        let mut lacks = false;
        // This ends with any server: each page ends further on than the one
        // before, or the list is given up. It is given up beyond `last` too,
        // which the first page sets from how many messages there are.
        let said = loop {
            if self.stopped() {
                return Ok(Pass::Stopped);
            }
            // So many may go between two pages without a gap.
            let quarter = |of: usize| (of / 4).max(1);
            let over = quarter(limit.min(given));
            let position = end.saturating_sub(over as u64);
            let (query, got) = match self.patiently(|| server.page(position, limit)) {
                Err(Trouble::Refused(text)) if limit > 2 => {
                    limit = (limit / 2).max(2);
                    diagnostic!("{}: {text}: asking for {limit} at once", self.name);
                    continue;
                }
                page => page?,
            };
            let ids = query.get("ids").and_then(Json::as_array);
            let ids = ids.ok_or_else(|| odd("no list of ids"))?;
            let from = query.get("position").and_then(Json::as_u64);
            if !ids.is_empty() && from != Some(position) {
                return Err(odd("another part of the list than was asked for"));
            }
            let said = query.get("total").and_then(Json::as_u64);
            // Without it nobody could tell whether all are listed.
            let said = said.ok_or_else(|| odd("not how many messages there are"))?;
            let last = *last.get_or_insert_with(|| {
                let grows = GROWS.saturating_mul(most as u64);
                said.saturating_mul(2).saturating_add(grows)
            });
            // Those of the page before, in whatever order it gave them.
            let near = messages.len().saturating_sub(2 * most);
            let near = messages.get(near..).unwrap_or_default();
            let known = |id: &&Json| near.iter().any(|one| id.as_str() == Some(&one.id));
            let again = ids.iter().filter(known).count();
            if again == 0 && position > 0 {
                return Ok(Pass::Changed);
            }
            given = ids.len();
            // It gives no more than lie over the page before: fewer may.
            if again == given && given < limit && quarter(given) < over && end < said {
                continue;
            }
            let list = got.get("list").and_then(Json::as_array);
            let list = list.ok_or_else(|| odd("no list of messages"))?;
            lacks |= list.len() < ids.len();
            for one in list {
                td_alloc::push_in(&ALLOC, &mut messages, message(one, &places)?)?;
            }
            let before = end;
            end = position.saturating_add(ids.len() as u64);
            if end >= said {
                break said;
            }
            let nothing_new = again == ids.len();
            // A server may say that there are more than it gives.
            if nothing_new && ids.len() < limit {
                lacks = true;
                break said;
            }
            if nothing_new || end <= before || end > last {
                return Ok(Pass::Changed);
            }
            self.say(&mut spoken, end, said, "listed");
        };
        messages.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        messages.dedup_by(|a, b| a.id == b.id);
        // If it gave fewer, the numbers agree only by those that went.
        if lacks && messages.len() as u64 >= said {
            return Ok(Pass::Changed);
        }
        Ok(Pass::Read(messages, said))
    }

    /// `read` counts those of which the digest is known.
    fn sums(
        &self,
        server: &impl Server,
        messages: &mut [Message],
        notes: &mut Notes,
        read: &mut u64,
    ) -> Result<Option<()>, Trouble> {
        let all = messages.len() as u64;
        let mut spoken = Instant::now();
        for message in messages {
            if self.stopped() {
                return Ok(None);
            }
            message.sum = notes.get(&message.id);
            if message.sum.is_none() {
                match self.sum(server, message)? {
                    Ok(sum) => message.sum = Some(sum),
                    Err(why) => message.why = why,
                }
                if let Some(sum) = &message.sum {
                    notes.add(&message.id, sum).map_err(|error| {
                        Trouble::Ends(text(format_args!("cannot note what was read: {error}")))
                    })?;
                }
            }
            *read += u64::from(message.sum.is_some());
            self.say(&mut spoken, *read, all, "read");
        }
        Ok(Some(()))
    }

    /// Or why not, if the server is there and does not give it.
    fn sum(&self, server: &impl Server, message: &Message) -> Result<Result<Sum, String>, Trouble> {
        let (mut tries, mut gone) = (0, 0);
        loop {
            match server.body(&message.blob) {
                Ok(body) if body.len() as u64 == message.size => {
                    return Ok(Ok(Sha256::digest(&body)));
                }
                Ok(body) => {
                    return Ok(Err(text(format_args!(
                        "{} bytes came of the {} that it has",
                        body.len(),
                        message.size
                    ))))
                }
                Err(Trouble::Refused(text)) => return Ok(Err(text)),
                Err(Trouble::Away(text)) => {
                    tries += 1;
                    if tries < TRIES {
                        (self.wait)(Duration::from_secs(1));
                    } else if gone == TRIES || server.folders().is_ok() {
                        return Ok(Err(text));
                    } else {
                        self.patiently(|| server.folders())?;
                        (tries, gone) = (0, gone + 1);
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn say(&self, spoken: &mut Instant, done: u64, all: u64, what: &str) {
        if spoken.elapsed() >= SAID_EVERY {
            *spoken = Instant::now();
            diagnostic!("{}: {done} of {all} messages {what}", self.name);
        }
    }
}

/// Where in a list of folders each one is, by its id.
pub(super) struct Places<'a>(Vec<(&'a str, usize)>);

impl<'a> Places<'a> {
    pub fn new(folders: &'a [Mailbox]) -> Result<Self, td_alloc::Error> {
        let mut places = td_alloc::with_capacity_in(&ALLOC, folders.len())?;
        for (at, folder) in folders.iter().enumerate() {
            td_alloc::push_in(&ALLOC, &mut places, (folder.id.as_str(), at))?;
        }
        places.sort_unstable();
        Ok(Self(places))
    }

    pub fn of(&self, id: &str) -> Option<usize> {
        let first = self.0.partition_point(|(one, _)| *one < id);
        let (one, at) = self.0.get(first)?;
        (*one == id).then_some(*at)
    }
}

fn text(arguments: std::fmt::Arguments<'_>) -> String {
    td_alloc::format_in(&ALLOC, arguments).unwrap_or_default()
}

fn odd(what: &str) -> Trouble {
    Trouble::Ends(text(format_args!("answer not understood: {what}")))
}

/// What `value` has as true, in the way of JMAP's sets.
fn set<'a>(value: Option<&'a Json>, what: &str) -> Result<impl Iterator<Item = &'a str>, Trouble> {
    let all = value.and_then(Json::as_object).ok_or_else(|| odd(what))?;
    let is = |(name, is): &'a (String, Json)| is.as_bool()?.then_some(name.as_str());
    Ok(all.iter().filter_map(is))
}

/// How much of a time stays before its `Z`, if it has a fraction of a second.
/// A server writes as many digits as it likes, and td-mta keeps three.
fn shortest(time: &str) -> Option<usize> {
    let (seconds, part) = time.strip_suffix('Z')?.split_once('.')?;
    if part.is_empty() || !part.bytes().all(|digit| digit.is_ascii_digit()) {
        return None;
    }
    let part = part.get(..3).unwrap_or(part).trim_end_matches('0');
    let point = usize::from(!part.is_empty());
    Some(seconds.len() + point + part.len())
}

fn message(one: &Json, all: &Places<'_>) -> Result<Message, Trouble> {
    let string = |name: &str| -> Result<String, Trouble> {
        let value = one.get(name).and_then(Json::as_str);
        Ok(td_alloc::string_in(
            &ALLOC,
            value.ok_or_else(|| odd(name))?,
        )?)
    };
    let (mut folders, mut flags) = (Vec::new(), Vec::new());
    for id in set(one.get("mailboxIds"), "mailboxIds")? {
        td_alloc::push_in(&ALLOC, &mut folders, all.of(id).unwrap_or(NOWHERE))?;
    }
    for flag in set(one.get("keywords"), "keywords")? {
        let mut flag = td_alloc::string_in(&ALLOC, flag)?;
        // Upper and lower case are the same flag (RFC 8621 section 4.1.1).
        flag.make_ascii_lowercase();
        td_alloc::push_in(&ALLOC, &mut flags, flag)?;
    }
    flags.sort_unstable();
    flags.dedup();
    let mut received = string("receivedAt")?;
    if let Some(length) = shortest(&received) {
        received.truncate(length);
        td_alloc::push_str_in(&ALLOC, &mut received, "Z")?;
    }
    Ok(Message {
        id: string("id")?,
        blob: string("blobId")?,
        received,
        size: one
            .get("size")
            .and_then(Json::as_u64)
            .ok_or_else(|| odd("size"))?,
        folders,
        flags,
        sum: None,
        why: String::new(),
    })
}
