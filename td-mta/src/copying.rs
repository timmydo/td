//! Reading an account of another server over JMAP, to copy it here
//! (SERVER.md, "Moving an account in"). Nothing is ever changed there.
//!
//! That server is not trusted: what it says is measured before memory is
//! taken for it, and is only text and numbers until it was checked.
use crate::{
    admission::work::Meter,
    clock::RuntimeClock,
    limits::MIB,
    outbound_http,
    ports::{self, Tick},
    receiving_headers::{own_identifier, HeaderError, Work},
};
use std::time::Instant;
use td_alloc::{Alloc, Budget, BudgetVec, Buffer};
use td_crypto::{Crypto, Digest, Provider};
use td_json::arena::{parse, Document, Object, ParseLimits, Token, Value};

/// The most messages in one answer. A page may have fewer.
pub const PAGE: usize = 256;
/// The longest answer that lists messages. [`Source::page`] asks for fewer
/// if so many do not fit, and one always does: 256 folders and 1,024 flags
/// are less than half of it.
const ANSWER: usize = 1 << 20;
/// The longest answer that lists the folders, which come all at once: more
/// than this server says of as many folders as an account may have.
const FOLDERS: usize = 8 << 20;
/// The longest message, which is also the longest that this server keeps.
pub const MESSAGE: usize = crate::storage::MAX_BODY_BYTES as usize;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// It did not answer, or not now.
    Away,
    /// It refuses the sign-in.
    SignIn,
    /// It has not what was asked for. It may be gone since it was listed.
    Gone,
    /// It said what no JMAP server says, or more than it may: about what.
    Answer(&'static str),
    /// There is no memory for it now.
    Capacity,
    /// The program is to end.
    Ending,
}

impl From<td_alloc::Error> for Error {
    fn from(_: td_alloc::Error) -> Self {
        Self::Capacity
    }
}

/// One request: a page if there is no body, else a JMAP call.
#[derive(Clone, Copy)]
pub struct Ask<'a> {
    pub url: &'a str,
    pub body: Option<&'a [u8]>,
    /// The longest answer that is taken.
    pub most: usize,
}

/// How a request gets to the other server.
pub trait Remote {
    /// Ask, and give `take` the answer in parts. They count only if this
    /// succeeds. An answer that `take` refuses is too long.
    fn ask(
        &mut self,
        ask: Ask<'_>,
        take: &mut dyn FnMut(&[u8]) -> Result<(), outbound_http::Error>,
    ) -> Result<(), Error>;

    /// The server is away: wait until it may be asked again, or say why it
    /// is not to be.
    fn wait(&mut self) -> Result<(), Error> {
        Err(Error::Away)
    }
}

/// Takes the parts of an answer; nothing where it begins, or begins again.
type Take<'a> = dyn FnMut(Option<&[u8]>) -> Result<(), outbound_http::Error> + 'a;

/// [`Remote::ask`] until the server is there.
fn ask(remote: &mut dyn Remote, ask: Ask<'_>, take: &mut Take<'_>) -> Result<(), Error> {
    loop {
        take(None).map_err(refused)?;
        match remote.ask(ask, &mut |part| take(Some(part))) {
            Err(Error::Away) => remote.wait()?,
            done => return done,
        }
    }
}

fn refused(error: outbound_http::Error) -> Error {
    use outbound_http::Error as E;
    match error {
        E::Status(401 | 403) => Error::SignIn,
        E::Status(404 | 410) => Error::Gone,
        E::Status(429 | 500..=599) | E::Transport | E::Deadline => Error::Away,
        E::Status(_) => Error::Answer("status"),
        E::Invalid => Error::Answer("address"),
        E::Capacity | E::Sink => Error::Answer("length"),
        E::Protocol => Error::Answer("http"),
        E::Crypto => Error::Capacity,
    }
}

/// Where the list of messages goes on: they come in the order in which they
/// were received, so what is deleted meanwhile moves only those of the same
/// second, and the next pass over the list finds what this one missed. One
/// pass may show a message twice.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Mark {
    /// The second of the last one, if there was any.
    second: Option<i64>,
    /// How many of that second there were.
    seen: u64,
}

impl Mark {
    /// Behind one more message of this second, whatever it is.
    pub fn skip(self) -> Self {
        Self {
            seen: self.seen + 1,
            ..self
        }
    }
}

/// A folder there.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Folder<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub parent: Option<&'a str>,
    pub role: Option<&'a str>,
    pub order: u32,
    pub subscribed: bool,
}

impl Folder<'_> {
    /// What tells this state of the folder from another one.
    pub fn state(&self) -> Result<[u8; 32], Error> {
        let mut state = State::new(b"folder")?;
        state.text(Some(self.name))?;
        state.text(self.parent)?;
        state.text(self.role)?;
        state.part(&self.order.to_be_bytes())?;
        state.part(&[u8::from(self.subscribed)])?;
        state.done()
    }
}

/// A message there, as the list shows it.
#[derive(Clone, Copy)]
pub struct Message<'a> {
    pub id: &'a str,
    pub blob: &'a str,
    pub thread: &'a str,
    pub size: usize,
    /// In milliseconds since 1970.
    pub received: i64,
    folders: Object<'a>,
    keywords: Object<'a>,
}

impl<'a> Message<'a> {
    /// The folders it is in, in the order of their ids.
    pub fn folders(&self) -> impl ExactSizeIterator<Item = &'a str> {
        self.folders.map(|(id, _)| id)
    }
    /// Its flags, in order.
    pub fn keywords(&self) -> impl ExactSizeIterator<Item = &'a str> {
        self.keywords.map(|(word, _)| word)
    }
    /// What tells this state of the message from another one. Its bytes,
    /// size and time are always the same.
    pub fn state(&self) -> Result<[u8; 32], Error> {
        let mut state = State::new(b"message")?;
        for list in [self.folders, self.keywords] {
            state.part(&(list.len() as u64).to_be_bytes())?;
            for (one, _) in list {
                state.text(Some(one))?;
            }
        }
        state.done()
    }
}

struct State(<Provider as Crypto>::Sha256);
impl State {
    fn new(kind: &[u8]) -> Result<Self, Error> {
        let mut state = Self(Provider.sha256().map_err(|_| Error::Capacity)?);
        state.part(kind)?;
        Ok(state)
    }
    fn part(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.0.update(bytes).map_err(|_| Error::Capacity)
    }
    fn text(&mut self, text: Option<&str>) -> Result<(), Error> {
        let length = text.map_or(u64::MAX, |text| text.len() as u64);
        self.part(&length.to_be_bytes())?;
        self.part(text.unwrap_or_default().as_bytes())
    }
    fn done(self) -> Result<[u8; 32], Error> {
        self.0.finish().map_err(|_| Error::Capacity)
    }
}

/// An answer and what reading it takes. Each asking replaces the one before.
pub struct Room<'b> {
    budget: &'b Budget,
    bytes: BudgetVec<u8>,
    tokens: Option<Buffer<Token>>,
}

impl<'b> Room<'b> {
    pub fn new(budget: &'b Budget) -> Result<Self, Error> {
        Ok(Self {
            budget,
            bytes: BudgetVec::new(budget).map_err(|_| Error::Capacity)?,
            tokens: None,
        })
    }

    fn ask(&mut self, remote: &mut dyn Remote, request: Ask<'_>) -> Result<(), Error> {
        self.tokens = None;
        let most = request.most;
        let bytes = &mut self.bytes;
        ask(remote, request, &mut |part| {
            let Some(part) = part else {
                bytes.clear();
                return Ok(());
            };
            if part.len() > most.saturating_sub(bytes.len()) {
                return Err(outbound_http::Error::Sink);
            }
            bytes
                .try_extend_from_slice(part)
                .map_err(|_| outbound_http::Error::Crypto)
        })
    }

    fn document(&mut self) -> Result<Document<'_>, Error> {
        // Each value but the first follows one of these.
        let marks = |byte: &&u8| matches!(byte, b'[' | b'{' | b',' | b':');
        let most = self.bytes.iter().filter(marks).count() + 1;
        let tokens = Buffer::filled(self.budget, most, Token::EMPTY);
        self.tokens = Some(tokens.map_err(|_| Error::Capacity)?);
        let tokens = self.tokens.as_mut().ok_or(Error::Capacity)?;
        let limits = ParseLimits {
            max_bytes: self.bytes.len(),
            max_depth: 16,
            max_tokens: most,
        };
        parse(&mut self.bytes, tokens, limits).map_err(|_| Error::Answer("json"))
    }
}

/// An account of another server.
pub struct Source<R> {
    remote: R,
    account: String,
    api: String,
    download: String,
}

impl<R: Remote> Source<R> {
    /// The account that signs in at `session`, the address of the server's
    /// JMAP session.
    pub fn open(mut remote: R, session: &str, room: &mut Room<'_>) -> Result<Self, Error> {
        let ask = Ask {
            url: session,
            body: None,
            most: ANSWER,
        };
        room.ask(&mut remote, ask)?;
        let root = room.document()?.root();
        let word = |name| text(root.get(name)).ok_or(Error::Answer("session"));
        let mail = root.get("primaryAccounts");
        let mail = mail.and_then(|all| all.get("urn:ietf:params:jmap:mail"));
        let (api, download) = (word("apiUrl")?, word("downloadUrl")?);
        let admission = Alloc::UNLIMITED;
        let own = |text| td_alloc::string_in(&admission, text);
        Ok(Self {
            account: own(name(mail, "session")?)?,
            api: own(api)?,
            download: own(download)?,
            remote,
        })
    }

    /// Its id there.
    pub fn account(&self) -> &str {
        &self.account
    }

    /// Wait as for a server that is away, which it said itself.
    pub fn wait(&mut self) -> Result<(), Error> {
        self.remote.wait()
    }

    /// All its folders, in the order in which it says them.
    pub fn folders<'r>(
        &mut self,
        room: &'r mut Room<'_>,
    ) -> Result<impl ExactSizeIterator<Item = Result<Folder<'r>, Error>>, Error> {
        let account = Text(&self.account);
        call(
            &mut self.remote,
            &self.api,
            room,
            FOLDERS,
            format_args!(
                "[[\"Mailbox/get\",{{\"accountId\":{account},\"ids\":null,\
                 \"properties\":[\"id\",\"name\",\"parentId\",\"role\",\"sortOrder\",\
                 \"isSubscribed\"]}},\"g\"]]"
            ),
        )?;
        let list = self.list(room.document()?.root(), "Mailbox/get", 0)?;
        Ok(list.map(|one| {
            let wrong = Error::Answer("folder");
            let maybe = |field: &str| match one.get(field) {
                None => Ok(None),
                Some(value) if value.is_null() => Ok(None),
                value => name(value, "folder").map(Some),
            };
            let order = one.get("sortOrder").map_or(Some(0), number);
            Ok(Folder {
                id: name(one.get("id"), "folder")?,
                name: text(one.get("name")).ok_or(wrong)?,
                parent: maybe("parentId")?,
                role: maybe("role")?,
                order: order.and_then(|n| u32::try_from(n).ok()).ok_or(wrong)?,
                subscribed: one.get("isSubscribed").and_then(Value::as_bool) == Some(true),
            })
        }))
    }

    /// The messages behind `mark`, at most `limit`, and where the list goes
    /// on, if it does: a page may be empty before its end. One that is too
    /// long is [`Error::Answer`] about its `"length"`, and shorter with a
    /// lower `limit`.
    pub fn page<'r>(
        &mut self,
        mark: Mark,
        limit: usize,
        room: &'r mut Room<'_>,
    ) -> Result<(BudgetVec<Message<'r>>, Option<Mark>), Error> {
        let account = Text(&self.account);
        let after = After(mark.second);
        let position = mark.seen;
        call(
            &mut self.remote,
            &self.api,
            room,
            ANSWER,
            format_args!(
                "[[\"Email/query\",{{\"accountId\":{account},{after}\"sort\":[{{\"property\":\
                 \"receivedAt\",\"isAscending\":true}}],\"position\":{position},\
                 \"limit\":{limit}}},\"q\"],[\"Email/get\",{{\"accountId\":{account},\
                 \"#ids\":{{\"resultOf\":\"q\",\"name\":\"Email/query\",\"path\":\"/ids\"}},\
                 \"properties\":[\"id\",\"blobId\",\"threadId\",\"mailboxIds\",\"keywords\",\
                 \"size\",\"receivedAt\"]}},\"g\"]]"
            ),
        )?;
        let budget = room.budget;
        let root = room.document()?.root();
        let listed = result(root, "Email/query", 0, &self.account)?;
        let listed = listed.get("ids").and_then(Value::as_array);
        let listed = listed.ok_or(Error::Answer("list"))?.len();
        let mut messages = BudgetVec::new(budget).map_err(|_| Error::Capacity)?;
        let mut next = mark;
        let list = self.list(root, "Email/get", 1)?;
        if listed == 0 {
            return Ok((messages, None));
        }
        if list.len() > listed {
            return Err(Error::Answer("list"));
        }
        for one in list {
            let message = message(one)?;
            messages.try_push(message).map_err(|_| Error::Capacity)?;
        }
        // The answer may have another order, and lacks what went meanwhile.
        messages.sort_unstable_by_key(|one| (one.received, one.id));
        for message in &messages {
            let second = Some(message.received.div_euclid(1000));
            if second < mark.second {
                return Err(Error::Answer("order"));
            }
            next = Mark {
                seen: if second == next.second { next.seen } else { 0 } + 1,
                second,
            };
        }
        // It must not show the same again if all of these went meanwhile.
        if messages.is_empty() {
            next.seen += listed as u64;
        }
        Ok((messages, Some(next)))
    }

    /// The bytes of `message`, which has not more than [`MESSAGE`].
    pub fn body(&mut self, message: &Message<'_>, budget: &Budget) -> Result<Buffer<u8>, Error> {
        let size = Some(message.size).filter(|size| (1..=MESSAGE).contains(size));
        let size = size.ok_or(Error::Answer("size"))?;
        let admission = Alloc::UNLIMITED;
        let url = Template {
            template: &self.download,
            fields: [
                ("accountId", &self.account),
                ("blobId", message.blob),
                ("name", "message.eml"),
                ("type", "message/rfc822"),
            ],
        };
        let url = td_alloc::format_in(&admission, format_args!("{url}"));
        let url = url.map_err(|_| Error::Answer("address"))?;
        let mut bytes = Buffer::filled(budget, size, 0u8).map_err(|_| Error::Capacity)?;
        let mut done = 0;
        let request = Ask {
            url: &url,
            body: None,
            most: size,
        };
        ask(&mut self.remote, request, &mut |part| {
            let Some(part) = part else {
                done = 0;
                return Ok(());
            };
            let end = done + part.len();
            let room = bytes.get_mut(done..end).ok_or(outbound_http::Error::Sink)?;
            room.copy_from_slice(part);
            done = end;
            Ok(())
        })?;
        if done != size {
            return Err(Error::Answer("size"));
        }
        Ok(bytes)
    }

    /// The objects that the `index`th answer lists.
    fn list<'r>(
        &self,
        root: Value<'r>,
        method: &str,
        index: usize,
    ) -> Result<td_json::arena::Array<'r>, Error> {
        let result = result(root, method, index, &self.account)?;
        let list = result.get("list").and_then(Value::as_array);
        list.ok_or(Error::Answer("list"))
    }
}

/// Ask for `calls`, a JSON array, at `url`.
fn call(
    remote: &mut dyn Remote,
    url: &str,
    room: &mut Room<'_>,
    most: usize,
    calls: std::fmt::Arguments<'_>,
) -> Result<(), Error> {
    let admission = Alloc::UNLIMITED;
    let body = td_alloc::format_in(
        &admission,
        format_args!(
            "{{\"using\":[\"urn:ietf:params:jmap:core\",\"urn:ietf:params:jmap:mail\"],\
             \"methodCalls\":{calls}}}"
        ),
    );
    let body = body.map_err(|_| Error::Capacity)?;
    let ask = Ask {
        url,
        body: Some(body.as_bytes()),
        most,
    };
    room.ask(remote, ask)
}

/// What the `index`th answer says, which is to `method`.
fn result<'r>(
    root: Value<'r>,
    method: &str,
    index: usize,
    account: &str,
) -> Result<Value<'r>, Error> {
    let responses = root.get("methodResponses");
    let mut responses = responses
        .and_then(Value::as_array)
        .ok_or(Error::Answer("jmap"))?;
    let mut parts = responses
        .nth(index)
        .and_then(Value::as_array)
        .ok_or(Error::Answer("jmap"))?;
    let named = parts.next().and_then(Value::as_str);
    let value = parts.next().ok_or(Error::Answer("jmap"))?;
    if named == Some("error") {
        return Err(match text(value.get("type")) {
            Some("serverUnavailable" | "serverFail") => Error::Away,
            Some("requestTooLarge") => Error::Answer("length"),
            _ => Error::Answer("jmap-error"),
        });
    }
    if named != Some(method) || text(value.get("accountId")) != Some(account) {
        return Err(Error::Answer("jmap"));
    }
    Ok(value)
}

fn message(one: Value<'_>) -> Result<Message<'_>, Error> {
    let wrong = Error::Answer("message");
    let set = |field: &str| {
        let set = one.get(field).and_then(Value::as_object).ok_or(wrong)?;
        let mut all = set;
        let good =
            all.all(|(name, on)| (1..=255).contains(&name.len()) && on.as_bool() == Some(true));
        if good {
            Ok(set)
        } else {
            Err(wrong)
        }
    };
    let size = one.get("size").and_then(number).ok_or(wrong)?;
    let keywords = set("keywords")?;
    if !keywords
        .map(|(word, _)| word)
        .all(crate::format::key::is_keyword)
    {
        return Err(wrong);
    }
    Ok(Message {
        id: name(one.get("id"), "message")?,
        blob: name(one.get("blobId"), "message")?,
        thread: name(one.get("threadId"), "message")?,
        // One that is too long for this machine is for this server too.
        size: usize::try_from(size).unwrap_or(usize::MAX),
        received: text(one.get("receivedAt")).and_then(time).ok_or(wrong)?,
        folders: set("mailboxIds")?,
        keywords,
    })
}

/// The message id that a message gives itself, by which an answer finds its
/// thread. None if its header cannot be read: it is copied all the same.
pub(crate) fn message_id(bytes: &[u8], end: Instant) -> Result<Option<String>, Error> {
    let clock = RuntimeClock::new();
    let deadline = clock.deadline_before(end).map_err(|_| Error::Capacity)?;
    let mut meter = Meter::new(deadline, crate::search_index::MESSAGE);
    let mut last = Tick(0);
    let mut work = Work {
        clock: &clock,
        deadline,
        meter: &mut meter,
        last: &mut last,
    };
    let admission = Alloc::UNLIMITED;
    match own_identifier(&admission, bytes, MIB, &mut work) {
        Err(HeaderError::Work(ports::Error::Deadline)) => Err(Error::Capacity),
        Err(_) => Ok(None),
        Ok(id) => Ok(id),
    }
}

fn text(value: Option<Value<'_>>) -> Option<&str> {
    value?.as_str()
}

/// An id or a name of at most 255 bytes.
fn name<'a>(value: Option<Value<'a>>, about: &'static str) -> Result<&'a str, Error> {
    text(value)
        .filter(|name| (1..=255).contains(&name.len()))
        .ok_or(Error::Answer(about))
}

fn number(value: Value<'_>) -> Option<u64> {
    value.as_number()?.parse().ok()
}

/// A UTC date in milliseconds, whose years have four digits as they have
/// here.
fn time(date: &str) -> Option<i64> {
    let date = date.strip_suffix('Z')?;
    let (date, part) = date.split_once('.').unwrap_or((date, "0"));
    if date.len() != 19 || part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let digits = part.bytes().chain([b'0'; 2]).take(3);
    let milliseconds = digits.fold(0, |all, digit| all * 10 + i64::from(digit - b'0'));
    let mut whole = [0; 20];
    let whole = td_alloc::format_into(&mut whole, format_args!("{date}Z")).ok()?;
    let seconds = td_civil::parse_rfc3339(whole)?;
    seconds.checked_mul(1000)?.checked_add(milliseconds)
}

/// A JSON string.
struct Text<'a>(&'a str);
impl std::fmt::Display for Text<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        td_json::write_escaped(self.0, out)
    }
}

/// The filter for what came in this second or later.
struct After(Option<i64>);
impl std::fmt::Display for After {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Some(second) = self.0 else {
            return Ok(());
        };
        let date = td_civil::unix_to_civil_utc_checked(second).ok_or(std::fmt::Error)?;
        write!(
            out,
            "\"filter\":{{\"after\":\"{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z\"}},",
            date.year, date.month, date.day, date.hour, date.minute, date.second
        )
    }
}

/// An address with its fields filled in.
struct Template<'a> {
    template: &'a str,
    fields: [(&'static str, &'a str); 4],
}
impl std::fmt::Display for Template<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut rest = self.template;
        while let Some((before, after)) = rest.split_once('{') {
            out.write_str(before)?;
            let (field, after) = after.split_once('}').ok_or(std::fmt::Error)?;
            let known = self.fields.iter().find(|(name, _)| *name == field);
            let (_, value) = known.ok_or(std::fmt::Error)?;
            for byte in value.bytes() {
                if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                    write!(out, "{}", char::from(byte))?;
                } else {
                    write!(out, "%{byte:02X}")?;
                }
            }
            rest = after;
        }
        out.write_str(rest)
    }
}

#[cfg(test)]
pub(crate) mod tests;
