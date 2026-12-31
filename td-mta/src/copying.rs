//! Reading an account of another server over JMAP, to copy it here
//! (SERVER.md, "Moving an account in"). Nothing is ever changed there.
//!
//! That server is not trusted: what it says is measured before memory is
//! taken for it, and is only text and numbers until it was checked.
use crate::{
    admission::work::Meter,
    clock::RuntimeClock,
    format::{
        key::{is_keyword, MAX_ANCHOR_BYTES},
        row::{is_role, MAX_SORT_ORDER},
    },
    limits::MIB,
    outbound_http,
    ports::Tick,
    receiving_headers::{own_identifier, Work},
};
use std::{fmt::Write as _, time::Instant};
use td_alloc::{Budget, BudgetString, BudgetVec, Buffer};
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
/// The longest address there, and the longest request, which names the
/// account three times.
const ADDRESS: usize = 8 << 10;
const REQUEST: usize = 8 << 10;
/// How much of it the ids of messages take that it asks about: the rest has
/// room for the account, and this for any id.
const NAMED: usize = 6 << 10;
/// How often the other server may fail at one message, while it answers
/// otherwise, until that one is left to the next pass. The pauses between
/// add up to seconds, so a thousand such messages take hours and not days.
pub const FAILS: usize = 4;
/// How often a request may be refused as such. JMAP also answers that when
/// it has too many of the same person at once, which passes. The pauses
/// between add up to four minutes. It is taken at its word at once where it
/// says itself that it takes no such request.
const REFUSALS: usize = 8;
/// How long an answer is that lists something, as a rule.
const LIST: usize = 100 << 10;
/// The longest message, which is also the longest that this server keeps.
pub const MESSAGE: usize = crate::storage::MAX_BODY_BYTES as usize;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// It did not answer, or not now.
    Away,
    /// It says that it failed.
    Fails,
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
    /// How long it should be, by what is known. The other server may be wrong
    /// about it.
    pub likely: usize,
    /// How often it is repeated if it is refused as such.
    pub refusals: usize,
}

/// How a request gets to the other server.
pub trait Remote {
    /// Ask, and give `take` the answer in parts. They count only if this
    /// succeeds. What `take` refuses ends the request with its error, which
    /// [`refused`] translates: `Sink` says that the answer is too long, and
    /// `Crypto` that there is no memory for it.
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

    /// What was asked for came. An answer may also say that the server is
    /// away.
    fn answered(&mut self) {}
}

/// Takes the parts of an answer; nothing where it begins, or begins again.
type Take<'a> = dyn FnMut(Option<&[u8]>) -> Result<(), outbound_http::Error> + 'a;

/// [`Remote::ask`] until the server is there. One that fails is for the
/// caller to ask again: it may do so at this request only.
fn ask(remote: &mut dyn Remote, ask: Ask<'_>, take: &mut Take<'_>) -> Result<(), Error> {
    let mut refusals = 0;
    loop {
        take(None).map_err(refused)?;
        match remote.ask(ask, &mut |part| take(Some(part))) {
            Err(Error::Away) => remote.wait()?,
            Err(Error::Answer("request")) if refusals < ask.refusals => {
                refusals += 1;
                remote.wait()?;
            }
            done => return done,
        }
    }
}

/// What an error of a request means to a copy, for every [`Remote`].
pub fn refused(error: outbound_http::Error) -> Error {
    use outbound_http::Error as E;
    match error {
        E::Status(401 | 403) => Error::SignIn,
        E::Status(404 | 410) => Error::Gone,
        E::Status(400) => Error::Answer("request"),
        E::Status(500) => Error::Fails,
        E::Status(429 | 501..=599) | E::Transport | E::Deadline => Error::Away,
        E::Status(_) => Error::Answer("status"),
        E::Invalid => Error::Answer("address"),
        E::Capacity | E::Sink => Error::Answer("length"),
        E::Protocol => Error::Answer("http"),
        E::Crypto => Error::Capacity,
    }
}

/// Where the list of messages goes on: behind so many of them. Their times
/// are not asked about, as nobody says where one without a time is, or
/// whether a filter by time shows it. What is deleted meanwhile moves the
/// list, so a pass over it may miss a message, or show one twice.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Mark {
    position: u64,
    /// The time of the last one that has one.
    received: i64,
}

impl Mark {
    /// Behind one more message, of which nothing is known.
    pub fn skip(self) -> Self {
        Self {
            position: self.position + 1,
            ..self
        }
    }
}

/// How many messages to ask about at once: as many as the other server says
/// it takes, and fewer while it refuses that, or fails at it, or says too
/// much. So a server whose limit is lower than it says is asked for less,
/// and a message that it fails at is found.
pub struct Batch {
    limit: usize,
    most: usize,
    fails: usize,
}

impl Batch {
    /// One request that cannot be a smaller one.
    pub fn one() -> Self {
        Self::of(1)
    }
    fn of(most: usize) -> Self {
        Self {
            limit: most,
            most,
            fails: 0,
        }
    }
    pub fn limit(&self) -> usize {
        self.limit
    }
    /// Whether to ask again after `error`, which has waited if that is what
    /// it takes. If not, it is about the one message that was asked for. An
    /// error that is about none is given back.
    pub fn again(&mut self, source: &mut Source<impl Remote>, error: Error) -> Result<bool, Error> {
        match error {
            Error::Away => source.wait()?,
            Error::Fails | Error::Capacity | Error::Answer("message" | "length" | "json") => {
                if self.limit > 1 {
                    self.limit /= 2;
                } else if error == Error::Fails && self.fails + 1 < FAILS {
                    self.fails += 1;
                    source.wait()?;
                } else {
                    return Ok(false);
                }
            }
            error => return Err(error),
        }
        Ok(true)
    }
    /// What was asked for came, or was given up.
    pub fn done(&mut self) {
        self.limit = self.most.min(self.limit * 2);
        self.fails = 0;
    }
}

/// A folder there. Its id and name are empty if it has none.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Folder<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub parent: Option<&'a str>,
    pub role: Option<&'a str>,
    pub order: u32,
    pub subscribed: bool,
    pub less: FolderLess<'a>,
}

/// All folders there, in the order in which they were said.
pub struct Folders {
    text: BudgetString,
    rows: BudgetVec<Row>,
}

/// One folder, whose texts stand behind each other from `start` on: its id,
/// its name, its parent, its role, and the role that it comes without.
struct Row {
    start: usize,
    lengths: [Option<usize>; 5],
    order: u32,
    subscribed: bool,
    less: [bool; 2],
}

impl Folders {
    fn new(budget: &Budget) -> Result<Self, Error> {
        Ok(Self {
            text: BudgetString::new(budget).map_err(|_| Error::Capacity)?,
            rows: BudgetVec::new(budget).map_err(|_| Error::Capacity)?,
        })
    }

    fn add(&mut self, folder: &Folder<'_>) -> Result<(), Error> {
        let start = self.text.len();
        let texts = [
            Some(folder.id),
            Some(folder.name),
            folder.parent,
            folder.role,
            folder.less.role,
        ];
        for text in texts.into_iter().flatten() {
            if self.text.len() + text.len() > FOLDERS {
                return Err(Error::Answer("length"));
            }
            self.text.try_push_str(text).map_err(|_| Error::Capacity)?;
        }
        let row = Row {
            start,
            lengths: texts.map(|text| text.map(str::len)),
            order: folder.order,
            subscribed: folder.subscribed,
            less: [folder.less.order, folder.less.parent],
        };
        self.rows.try_push(row).map_err(|_| Error::Capacity)
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = Folder<'_>> {
        self.rows.iter().map(|row| {
            let mut at = row.start;
            let [id, name, parent, role, less] = row.lengths.map(|length| {
                let start = at;
                at += length?;
                self.text.get(start..at)
            });
            let [order, is_apart] = row.less;
            Folder {
                id: id.unwrap_or_default(),
                name: name.unwrap_or_default(),
                parent,
                role,
                order: row.order,
                subscribed: row.subscribed,
                less: FolderLess {
                    role: less,
                    order,
                    parent: is_apart,
                },
            }
        })
    }
}

/// What of a folder no folder here may have, so that it comes without it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FolderLess<'a> {
    pub role: Option<&'a str>,
    pub order: bool,
    pub parent: bool,
}

/// What tells how a folder here is from how it was, or is to be.
pub fn folder_state(
    name: &str,
    parent: Option<&[u8; 16]>,
    role: Option<&str>,
    order: u32,
    subscribed: bool,
) -> Result<[u8; 32], Error> {
    let mut state = State::new(b"folder")?;
    state.text(Some(name))?;
    state.part(&[u8::from(parent.is_some())])?;
    state.part(parent.map_or(&[], |parent| parent))?;
    state.text(role)?;
    state.part(&order.to_be_bytes())?;
    state.part(&[u8::from(subscribed)])?;
    state.done()
}

/// The same for a message in these `folders`, in the order of their ids,
/// with these `flags`. `more` says that it is to get others yet, in another
/// Txn: the last bit keeps that.
pub fn message_state<'a>(
    folders: &[[u8; 16]],
    flags: impl Iterator<Item = &'a str>,
    more: bool,
) -> Result<[u8; 32], Error> {
    let mut state = State::new(b"message")?;
    state.part(&(folders.len() as u64).to_be_bytes())?;
    for folder in folders {
        state.part(folder)?;
    }
    for flag in flags {
        state.text(Some(flag))?;
    }
    let mut state = state.done()?;
    let [.., last] = &mut state;
    *last = (*last & !MORE) | if more { MORE } else { 0 };
    Ok(state)
}

/// The bit of a message's state that says whether it is to get more.
const MORE: u8 = 1;

/// Whether a message with this state was to get more folders or flags.
pub fn lacks_more(state: &[u8; 32]) -> bool {
    let [.., last] = state;
    last & MORE != 0
}

/// Whether a message was noted with the state that it has, whatever it was to
/// get yet.
pub fn is_noted(noted: &[u8; 32], is: &[u8; 32]) -> bool {
    let ([noted @ .., last], [is @ .., other]) = (noted, is);
    noted == is && (last ^ other) & !MORE == 0
}

/// A message there, as the list shows it. Whatever of it cannot be used is
/// left out ([`Message::less`]): only its id and that of its bytes have to be
/// right, as nothing can be asked for without them.
#[derive(Clone, Copy)]
pub struct Message<'a> {
    pub id: &'a str,
    pub blob: &'a str,
    pub thread: Option<&'a str>,
    /// What the list says, if it says one.
    pub size: Option<usize>,
    /// In milliseconds since 1970. The time of the messages before it if it
    /// has none.
    pub received: i64,
    dated: bool,
    folders: Option<Object<'a>>,
    keywords: Option<Object<'a>>,
}

/// What a message is copied without.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Less<'a> {
    /// A flag that JMAP does not allow. Stored, nobody could read the
    /// message any more.
    Flag(&'a str),
    /// What stands for its flags is no list of them.
    Flags,
    /// A folder that the account does not have.
    Folder(&'a str),
    /// It is in no folder that the account has.
    Folders,
    /// It has no time of its own.
    Time,
    /// It is a thread of its own, as nothing says which one it is in.
    Thread,
}

/// The names in a set whose value is true.
fn names<'a>(set: Option<Object<'a>>) -> impl Iterator<Item = &'a str> {
    let set = set.into_iter().flatten();
    set.filter_map(|(name, on)| (on.as_bool() == Some(true)).then_some(name))
}

impl<'a> Message<'a> {
    /// The folders it is in, in the order of their ids.
    pub fn folders(&self) -> impl Iterator<Item = &'a str> {
        names(self.folders).filter(|id| is_id(id))
    }
    /// Its flags that can be stored, in order.
    pub fn keywords(&self) -> impl Iterator<Item = &'a str> {
        names(self.keywords).filter(|word| is_keyword(word))
    }
    /// Whether its flags were understood.
    pub fn has_flags(&self) -> bool {
        self.keywords.is_some()
    }
    /// What it is copied without, if `has` says which folders there are.
    pub fn less(&self, has: impl Fn(&str) -> bool) -> impl Iterator<Item = Less<'a>> {
        let flags = names(self.keywords).filter(|word| !is_keyword(word));
        let some = self.folders().any(&has);
        let folders = names(self.folders).filter(move |id| !is_id(id) || !has(id));
        let whole = [
            (self.keywords.is_none(), Less::Flags),
            (!some, Less::Folders),
            (!self.dated, Less::Time),
            (self.thread.is_none(), Less::Thread),
        ];
        let whole = whole
            .into_iter()
            .filter_map(|(is, what)| is.then_some(what));
        whole
            .chain(flags.map(Less::Flag))
            .chain(folders.map(Less::Folder))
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
            take(bytes, part, most)
        })
    }

    fn document(&mut self) -> Result<Document<'_>, Error> {
        let most = marks(&self.bytes) + 1;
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

/// How many places of a JSON text a value can follow. Each value but the
/// first follows one, and none is in a string.
fn marks(text: &[u8]) -> usize {
    let (mut inside, mut escaped) = (false, false);
    let is_mark = |byte: &&u8| {
        let plain = !std::mem::take(&mut escaped);
        match byte {
            b'"' if plain => inside = !inside,
            b'\\' if plain && inside => escaped = true,
            _ => {}
        }
        !inside && matches!(byte, b'[' | b'{' | b',' | b':')
    };
    text.iter().filter(is_mark).count()
}

/// Put `part` behind `bytes`, of which there may be at `most` so many.
fn take(bytes: &mut BudgetVec<u8>, part: &[u8], most: usize) -> Result<(), outbound_http::Error> {
    if part.len() > most.saturating_sub(bytes.len()) {
        return Err(outbound_http::Error::Sink);
    }
    bytes
        .try_extend_from_slice(part)
        .map_err(|_| outbound_http::Error::Crypto)
}

/// What the other server says of the id of a message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Is {
    There,
    /// It has none with this id.
    Gone,
    Unsaid,
}

/// An account of another server.
pub struct Source<R> {
    remote: R,
    session: BudgetString,
    account: BudgetString,
    api: BudgetString,
    download: BudgetString,
    /// The most messages that it lets one ask about at once.
    most: usize,
    /// It says that it takes one call at a time.
    single: bool,
}

impl<R: Remote> Source<R> {
    /// The account that signs in at `session`, the address of the server's
    /// JMAP session.
    pub fn open(mut remote: R, session: &str, room: &mut Room<'_>) -> Result<Self, Error> {
        let ask = Ask {
            url: session,
            body: None,
            most: ANSWER,
            likely: LIST,
            refusals: 0,
        };
        while let Err(error) = room.ask(&mut remote, ask) {
            if error != Error::Fails {
                return Err(error);
            }
            remote.wait()?;
        }
        remote.answered();
        let budget = room.budget;
        let root = room.document()?.root();
        let word = |name| text(root.get(name)).ok_or(Error::Answer("session"));
        let mail = root.get("primaryAccounts");
        let mail = mail.and_then(|all| all.get("urn:ietf:params:jmap:mail"));
        let (api, download) = (word("apiUrl")?, word("downloadUrl")?);
        let core = root.get("capabilities");
        let core = core.and_then(|all| all.get("urn:ietf:params:jmap:core"));
        let limit = |name| core.and_then(|core| number(core.get(name)?));
        let most = limit("maxObjectsInGet").and_then(|most| usize::try_from(most).ok());
        let own = |text| BudgetString::copy(budget, text).map_err(|_| Error::Capacity);
        let source = Self {
            account: own(name(mail, "session")?)?,
            session: own(session)?,
            api: own(api)?,
            download: own(download)?,
            // One that lets nobody ask for anything means something else.
            most: most
                .filter(|most| *most > 0)
                .map_or(PAGE, |most| most.min(PAGE)),
            single: limit("maxCallsInRequest") == Some(1),
            remote,
        };
        // The address of any message fits, or none is asked for.
        let longest = std::str::from_utf8(&[b'%'; 255]).map_err(|_| Error::Answer("address"))?;
        source.address(longest, &mut [0; ADDRESS])?;
        if source.api.len() > ADDRESS {
            return Err(Error::Answer("address"));
        }
        Ok(source)
    }

    /// Where the bytes `blob` are.
    fn address<'r>(&self, blob: &str, room: &'r mut [u8; ADDRESS]) -> Result<&'r str, Error> {
        let url = Template {
            template: &self.download,
            fields: [
                ("accountId", &self.account),
                ("blobId", blob),
                ("name", "message.eml"),
                ("type", "message/rfc822"),
            ],
        };
        td_alloc::format_into(room, format_args!("{url}")).map_err(|_| Error::Answer("address"))
    }

    /// Its id there.
    pub fn account(&self) -> &str {
        &self.account
    }

    pub fn batch(&self) -> Batch {
        Batch::of(self.most)
    }

    /// Wait as for a server that is away, which it said itself.
    pub fn wait(&mut self) -> Result<(), Error> {
        self.remote.wait()
    }

    /// All its folders, in the order in which it says them.
    pub fn folders(&mut self, room: &mut Room<'_>) -> Result<Folders, Error> {
        let mut all = Folders::new(room.budget)?;
        match self.some_folders(None, &mut all, room) {
            // They are more than it gives at once.
            Err(Error::Answer("length")) => {}
            done => return done.map(|_| all),
        }
        let mut batch = self.batch();
        for _ in 0..FAILS {
            all.text.clear();
            all.rows.clear();
            let (mut position, mut state) = (0, None);
            let is_one = loop {
                // Each has an id, and all have to fit.
                if position > FOLDERS {
                    return Err(Error::Answer("length"));
                }
                let before = (all.text.len(), all.rows.len());
                match self.some_folders(Some((position, batch.limit())), &mut all, room) {
                    Ok((listed, now)) => {
                        if *state.get_or_insert(now) != now {
                            break false;
                        }
                        if listed == 0 {
                            break true;
                        }
                        position += listed;
                        batch.done();
                    }
                    Err(error) => {
                        // Some of them may have been taken.
                        all.text.truncate(before.0);
                        all.rows.truncate(before.1);
                        if error == Error::Answer("method") {
                            return Err(Error::Answer("folders"));
                        }
                        if !batch.again(self, error)? {
                            return Err(error);
                        }
                    }
                }
            };
            // One that was made or deleted meanwhile moved the others.
            if is_one {
                return Ok(all);
            }
        }
        // It is too busy now.
        Err(Error::Fails)
    }

    /// Put behind `all` every folder, or of a list of them the ones behind
    /// the first so many, at most so many. Says how many the list showed
    /// there, and what its state was, by a digest.
    fn some_folders(
        &mut self,
        part: Option<(usize, usize)>,
        all: &mut Folders,
        room: &mut Room<'_>,
    ) -> Result<(usize, [u8; 32]), Error> {
        const FIELDS: &str = "\"properties\":[\"id\",\"name\",\"parentId\",\"role\",\
                              \"sortOrder\",\"isSubscribed\"]";
        let account = Text(&self.account);
        let (remote, api, single) = (&mut self.remote, &self.api, self.single);
        match part {
            None => call(
                remote,
                api,
                room,
                (FOLDERS, REFUSALS),
                format_args!(
                    "[[\"Mailbox/get\",{{\"accountId\":{account},\"ids\":null,{FIELDS}}},\"g\"]]"
                ),
            )?,
            Some((position, limit)) => call(
                remote,
                api,
                room,
                (ANSWER, twice(single)),
                format_args!(
                    "[[\"Mailbox/query\",{{\"accountId\":{account},\"position\":{position},\
                     \"limit\":{limit}}},\"q\"],\
                     [\"Mailbox/get\",{{\"accountId\":{account},\
                     \"#ids\":{{\"resultOf\":\"q\",\"name\":\"Mailbox/query\",\
                     \"path\":\"/ids\"}},{FIELDS}}},\"g\"]]"
                ),
            )
            .map_err(|error| two(single, error))?,
        }
        let root = room.document()?.root();
        let mut listed = 0;
        let mut state = State::new(b"list")?;
        if part.is_some() {
            let said = result(root, "Mailbox/query", 0, &self.account)?;
            let ids = said.get("ids").and_then(Value::as_array);
            listed = ids.ok_or(Error::Answer("list"))?.len();
            state.text(text(said.get("queryState")))?;
        }
        let list = self.list(root, "Mailbox/get", usize::from(part.is_some()))?;
        for one in list {
            all.add(&folder(one))?;
        }
        self.remote.answered();
        Ok((listed, state.done()?))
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
        let query = Query {
            account: &self.account,
            mark,
            limit,
        };
        call(
            &mut self.remote,
            &self.api,
            room,
            (ANSWER, twice(self.single)),
            format_args!(
                "[{query},[\"Email/get\",{{\"accountId\":{account},\
                 \"#ids\":{{\"resultOf\":\"q\",\"name\":\"Email/query\",\"path\":\"/ids\"}},\
                 \"properties\":[\"id\",\"blobId\",\"threadId\",\"mailboxIds\",\"keywords\",\
                 \"size\",\"receivedAt\"]}},\"g\"]]"
            ),
        )
        .map_err(|error| two(self.single, error))?;
        let budget = room.budget;
        let root = room.document()?.root();
        let listed = result(root, "Email/query", 0, &self.account)?;
        let listed = listed.get("ids").and_then(Value::as_array);
        let listed = listed.ok_or(Error::Answer("list"))?;
        let mut messages = BudgetVec::new(budget).map_err(|_| Error::Capacity)?;
        let list = self.list(root, "Email/get", 1)?;
        if list.len() > listed.len() {
            return Err(Error::Answer("list"));
        }
        self.remote.answered();
        if listed.len() == 0 {
            return Ok((messages, None));
        }
        for one in list {
            let message = message(one)?;
            messages.try_push(message).map_err(|_| Error::Capacity)?;
        }
        // The answer may have another order than the list, and lacks what
        // went meanwhile.
        let mut place = 0;
        for id in listed {
            let mut rest = messages.iter().skip(place);
            if let Some(ahead) = rest.position(|one| Some(one.id) == id.as_str()) {
                messages.swap(place, place + ahead);
                place += 1;
            }
        }
        let mut received = mark.received;
        for message in messages.iter_mut() {
            if message.dated {
                received = message.received;
            }
            message.received = received;
        }
        // It must not show the same again if all of these went meanwhile.
        let shown = match messages.len() {
            0 => listed.len(),
            shown => shown,
        };
        let next = Mark {
            position: mark.position + shown as u64,
            received,
        };
        Ok((messages, Some(next)))
    }

    /// How many messages it says there are. None if it does not say.
    pub fn total(&mut self, room: &mut Room<'_>) -> Result<Option<u64>, Error> {
        let account = Text(&self.account);
        let calls = format_args!(
            "[[\"Email/query\",{{\"accountId\":{account},\"position\":0,\"limit\":1,\
             \"calculateTotal\":true}},\"q\"]]"
        );
        call(&mut self.remote, &self.api, room, (ANSWER, REFUSALS), calls)?;
        let said = result(room.document()?.root(), "Email/query", 0, &self.account)?;
        self.remote.answered();
        Ok(said.get("total").and_then(number))
    }

    /// Ask about as many of these ids as one request takes, from the first
    /// on, and give what is said of each. A first one that none takes is
    /// [`Error::Answer`] about the `"message"`.
    pub fn find(&mut self, ids: &[&str], room: &mut Room<'_>) -> Result<BudgetVec<Is>, Error> {
        let mut length = Length(0);
        let fits = |id: &&&str| write!(length, "{},", Text(id)).is_ok() && length.0 <= NAMED;
        let asked = ids.iter().take_while(fits).count();
        let ids = ids.get(..asked).filter(|ids| !ids.is_empty());
        let ids = ids.ok_or(Error::Answer("message"))?;
        let (account, names) = (Text(&self.account), Names(ids));
        let calls = format_args!(
            "[[\"Email/get\",{{\"accountId\":{account},\"ids\":[{names}],\
             \"properties\":[\"id\"]}},\"g\"]]"
        );
        call(&mut self.remote, &self.api, room, (ANSWER, REFUSALS), calls)?;
        let budget = room.budget;
        let root = room.document()?.root();
        let list = self.list(root, "Email/get", 0)?;
        let gone = result(root, "Email/get", 0, &self.account)?;
        let gone = gone.get("notFound").and_then(Value::as_array);
        let mut all = BudgetVec::new(budget).map_err(|_| Error::Capacity)?;
        for id in ids {
            let is = |one: Value<'_>| text(Some(one)) == Some(*id);
            let (mut list, mut gone) = (list, gone);
            let is_there = list.any(|one| one.get("id").is_some_and(is));
            let is_gone = gone.as_mut().is_some_and(|gone| gone.any(is));
            all.try_push(match (is_there, is_gone) {
                (true, _) => Is::There,
                (false, true) => Is::Gone,
                (false, false) => Is::Unsaid,
            })
            .map_err(|_| Error::Capacity)?;
        }
        self.remote.answered();
        Ok(all)
    }

    /// The id of the message behind `mark`, if there is one. That much is
    /// known also of one that [`Source::page`] cannot give.
    pub fn next<'r>(
        &mut self,
        mark: Mark,
        room: &'r mut Room<'_>,
    ) -> Result<Option<&'r str>, Error> {
        let query = Query {
            account: &self.account,
            mark,
            limit: 1,
        };
        let calls = format_args!("[{query}]");
        call(&mut self.remote, &self.api, room, (ANSWER, REFUSALS), calls)?;
        let listed = result(room.document()?.root(), "Email/query", 0, &self.account)?;
        let listed = listed.get("ids").and_then(Value::as_array);
        let mut listed = listed.ok_or(Error::Answer("list"))?;
        self.remote.answered();
        // Whatever it is, there is one.
        Ok(listed.next().map(|id| id.as_str().unwrap_or_default()))
    }

    /// The bytes of `message`. More than [`MESSAGE`] are [`Error::Answer`]
    /// about its `"length"`, and none about `"nothing"`.
    pub fn body(&mut self, message: &Message<'_>, budget: &Budget) -> Result<BudgetVec<u8>, Error> {
        let mut bytes = self.bytes(message, budget)?;
        // Either the list is wrong, or this was not all of it. What comes a
        // second time counts.
        if message.size.is_some_and(|size| size != bytes.len()) {
            drop(bytes);
            bytes = self.bytes(message, budget)?;
        }
        if bytes.is_empty() {
            return Err(Error::Answer("nothing"));
        }
        Ok(bytes)
    }

    fn bytes(&mut self, message: &Message<'_>, budget: &Budget) -> Result<BudgetVec<u8>, Error> {
        let mut room = [0; ADDRESS];
        let url = self.address(message.blob, &mut room)?;
        let mut bytes = BudgetVec::new(budget).map_err(|_| Error::Capacity)?;
        let mut fails = 0;
        let request = Ask {
            url,
            body: None,
            most: MESSAGE,
            likely: message.size.map_or(MESSAGE, |size| size.min(MESSAGE)),
            refusals: 0,
        };
        loop {
            bytes.clear();
            let asked = self
                .remote
                .ask(request, &mut |part| take(&mut bytes, part, MESSAGE));
            match asked {
                Err(Error::Away) => self.remote.wait()?,
                Err(Error::SignIn) if self.is_well() => return Err(Error::Answer("refused")),
                Err(Error::Fails) => {
                    fails += 1;
                    // One message must not hold up all others for ever.
                    if fails % FAILS == 0 && self.is_well() {
                        return Err(Error::Answer("fails"));
                    }
                    self.remote.wait()?;
                }
                done => break done?,
            }
        }
        self.remote.answered();
        Ok(bytes)
    }

    /// Whether it answers, though it fails at something.
    fn is_well(&mut self) -> bool {
        let ask = Ask {
            url: &self.session,
            body: None,
            most: ANSWER,
            likely: LIST,
            refusals: 0,
        };
        let well = self.remote.ask(ask, &mut |_| Ok(())).is_ok();
        if well {
            self.remote.answered();
        }
        well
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

/// Ask for `calls`, a JSON array, at `url`. Its answer may be `most` long, and
/// it may be refused so many times.
fn call(
    remote: &mut dyn Remote,
    url: &str,
    room: &mut Room<'_>,
    (most, refusals): (usize, usize),
    calls: std::fmt::Arguments<'_>,
) -> Result<(), Error> {
    let mut buffer = [0; REQUEST];
    let body = td_alloc::format_into(
        &mut buffer,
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
        likely: LIST,
        refusals,
    };
    room.ask(remote, ask)
}

/// How often a request of two calls may be refused.
fn twice(single: bool) -> usize {
    match single {
        true => 0,
        false => REFUSALS,
    }
}

/// What it means that a request of two calls was refused.
fn two(single: bool, error: Error) -> Error {
    match error {
        Error::Answer("request") if single => Error::Answer("calls"),
        error => error,
    }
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
            Some("serverUnavailable") => Error::Away,
            Some("serverFail") => Error::Fails,
            Some("requestTooLarge") => Error::Answer("length"),
            Some("unknownMethod") => Error::Answer("method"),
            _ => Error::Answer("jmap-error"),
        });
    }
    if named != Some(method) || text(value.get("accountId")) != Some(account) {
        return Err(Error::Answer("jmap"));
    }
    Ok(value)
}

fn folder(one: Value<'_>) -> Folder<'_> {
    let maybe = |field: &str| one.get(field).filter(|value| !value.is_null());
    let role = text(maybe("role")).filter(|role| is_role(role));
    let order = one.get("sortOrder").map_or(Some(0), number);
    let fit = order.and_then(|n| u32::try_from(n).ok());
    let fit = fit.filter(|n| *n <= MAX_SORT_ORDER);
    let parent = name(maybe("parentId"), "folder").ok();
    Folder {
        id: name(one.get("id"), "folder").unwrap_or_default(),
        name: text(one.get("name")).unwrap_or_default(),
        parent,
        role,
        // The end is the nearest to what is behind it.
        order: fit.unwrap_or(MAX_SORT_ORDER),
        subscribed: one.get("isSubscribed").and_then(Value::as_bool) == Some(true),
        less: FolderLess {
            role: maybe("role")
                .filter(|_| role.is_none())
                .map(|role| text(Some(role)).unwrap_or_default()),
            order: fit.is_none(),
            parent: maybe("parentId").is_some() && parent.is_none(),
        },
    }
}

/// One without a time has none yet.
fn message(one: Value<'_>) -> Result<Message<'_>, Error> {
    let set = |field: &str| one.get(field).and_then(Value::as_object);
    let size = one.get("size").and_then(number);
    let received = text(one.get("receivedAt")).and_then(time);
    Ok(Message {
        id: name(one.get("id"), "message")?,
        blob: name(one.get("blobId"), "message")?,
        thread: name(one.get("threadId"), "message").ok(),
        size: size.and_then(|size| usize::try_from(size).ok()),
        received: received.unwrap_or(0),
        dated: received.is_some(),
        folders: set("mailboxIds"),
        keywords: set("keywords"),
    })
}

/// The message id that a message gives itself, by which an answer finds its
/// thread, held in `room`. None if its header cannot be read: it is copied
/// all the same.
pub(crate) fn message_id<'r>(
    bytes: &[u8],
    end: Instant,
    room: &'r mut [u8; MAX_ANCHOR_BYTES],
) -> Option<&'r str> {
    let clock = RuntimeClock::new();
    let deadline = clock.deadline_before(end).ok()?;
    let mut meter = Meter::new(deadline, crate::search_index::MESSAGE);
    let mut last = Tick(0);
    let mut work = Work {
        clock: &clock,
        deadline,
        meter: &mut meter,
        last: &mut last,
    };
    own_identifier(bytes, MIB, room, &mut work).ok().flatten()
}

fn text(value: Option<Value<'_>>) -> Option<&str> {
    value?.as_str()
}

/// Whether the store can hold this id: of at most 255 bytes, and without a
/// NUL. Everything that comes from there as an id goes through here.
fn is_id(id: &str) -> bool {
    (1..=255).contains(&id.len()) && !id.contains('\0')
}

fn name<'a>(value: Option<Value<'a>>, about: &'static str) -> Result<&'a str, Error> {
    let id = text(value).filter(|id| is_id(id));
    id.ok_or(Error::Answer(about))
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

/// Counts what is written to it.
struct Length(usize);
impl std::fmt::Write for Length {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.0 += text.len();
        Ok(())
    }
}

/// JSON strings, as they are in a list.
struct Names<'a>(&'a [&'a str]);
impl std::fmt::Display for Names<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (at, name) in self.0.iter().enumerate() {
            let comma = if at == 0 { "" } else { "," };
            write!(out, "{comma}{}", Text(name))?;
        }
        Ok(())
    }
}

/// A JSON string.
struct Text<'a>(&'a str);
impl std::fmt::Display for Text<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        td_json::write_escaped(self.0, out)
    }
}

/// The call that lists at most `limit` messages behind `mark`.
struct Query<'a> {
    account: &'a str,
    mark: Mark,
    limit: usize,
}
impl std::fmt::Display for Query<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { mark, limit, .. } = self;
        let (account, position) = (Text(self.account), mark.position);
        write!(
            out,
            "[\"Email/query\",{{\"accountId\":{account},\"sort\":[{{\"property\":\
             \"receivedAt\",\"isAscending\":true}}],\"position\":{position},\
             \"limit\":{limit}}},\"q\"]"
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
