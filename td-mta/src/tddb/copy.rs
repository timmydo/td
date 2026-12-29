//! Copying an account from another server (SERVER.md, "Moving an account
//! in"). What there is, is listed afresh each time and compared with the rows
//! of `copied`; one Txn stores a message and its row. So a run that is cut
//! off anywhere goes on with the next one, and nothing is copied twice.
use super::{
    change::{Calls, Id},
    publish::{refusal, until, upload, Content, Stop},
    service::{at_epoch, folders, id, sequence, sequence_within, Store},
    RoleSocket,
};
use crate::{
    copying::{self, Ask, Mark, Message, Remote, Room, Source, PAGE},
    ids::{AccountId, StoreEpoch},
    outbound_http,
    ports::Error,
};
use std::{
    cell::Cell,
    time::{Duration, Instant},
};
use td_alloc::BudgetVec;
use td_crypto::{Entropy, SystemEntropy};
use td_db_client::wire::{AbortReason, Arg, CallIn};
use td_db_types::Value;
use td_mta_schema::{
    abort,
    snapshot::{self, singleton},
    write::{Failure as Refused, Role, Writer},
};

mod folders;
pub use folders::Unfit;

/// The kinds of `copied`, which are those of changes.
const FOLDER: u64 = 1;
const THREAD: u64 = 2;
const EMAIL: u64 = 3;

/// How long one step may take, such as storing the longest message.
const STEP: Duration = Duration::from_secs(600);
/// How long to leave the other server or the store alone, at first and at
/// most. How often they are asked again has no limit.
const PAUSE: Duration = Duration::from_secs(1);
const PAUSE_MAX: Duration = Duration::from_secs(300);
/// How often the store is told how far a copy is, at least while it moves.
const TELL: Duration = Duration::from_secs(5);

/// How many flags and folders of a message are stored in the Txn that stores
/// it. With more, its state is noted as another one than it has.
const TOGETHER: usize = 200;
const _: () = assert!(8 + 2 * TOGETHER as u64 <= td_mta_schema::fit::TXN_CALLS);
const _: () = assert!(TOGETHER as u64 <= td_mta_schema::fit::TOUCH_CALL_MAILBOXES);

/// One account that is copied.
#[derive(Clone, Copy)]
pub struct Copy<'a> {
    pub store: Store<'a>,
    pub epoch: StoreEpoch,
    pub account: AccountId,
    /// The number that the store gave this run of the copy when it was
    /// opened. It writes nothing any more once there is another one.
    pub run: u64,
    /// Wait for so long. False says that the program is to end.
    pub wait: &'a dyn Fn(Duration) -> bool,
}

/// What one pass over the list there found.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Count {
    /// The messages there, and those of them that are here.
    pub there: u64,
    pub here: u64,
    /// Those that cannot be copied.
    pub failed: u64,
}

/// Why a copy ended before its end.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Halt {
    /// The program is to end. The copy goes on when it is started again.
    Ending,
    /// It was ended by the operator, or never opened.
    Closed,
    There(copying::Error),
    Store(Error),
    Folder(Unfit),
}

const COPYING: &str = fits("copying");
const WAITING: &str = fits("waiting for the other server");
const COMPLETE: &str = fits("complete");
const PART: &str = fits("not complete");

/// What `copies.state` holds, or this does not compile.
const fn fits(state: &str) -> &str {
    assert!(state.len() <= 32);
    state
}

impl Halt {
    /// What the store keeps of it, if a person has to do something first.
    fn state(self) -> Option<&'static str> {
        use copying::Error as There;
        Some(match self {
            Self::Ending | Self::Closed => return None,
            Self::There(There::SignIn) => const { fits("sign-in refused") },
            Self::There(There::Gone) => const { fits("address not found") },
            Self::There(_) => const { fits("answer not understood") },
            // The epoch is checked first, and `tell` then fails as well.
            Self::Store(Error::Conflict) => const { fits("another account than before") },
            Self::Store(_) => const { fits("failed") },
            Self::Folder(Unfit::Taken) => const { fits("a folder name is taken here") },
            Self::Folder(Unfit::Full) => const { fits("too many folders") },
            Self::Folder(Unfit::Name) => const { fits("a folder name is not allowed") },
        })
    }
}
impl From<Error> for Halt {
    fn from(error: Error) -> Self {
        match error {
            Error::NotFound => Self::Closed,
            error => Self::Store(error),
        }
    }
}
impl From<copying::Error> for Halt {
    fn from(error: copying::Error) -> Self {
        match error {
            copying::Error::Ending => Self::Ending,
            copying::Error::Capacity => Self::Store(Error::Capacity),
            error => Self::There(error),
        }
    }
}

/// What was noted of an id there.
#[derive(Clone, Copy, Debug)]
struct Noted {
    object: Id,
    state: [u8; 32],
}

struct Run<'a> {
    copy: Copy<'a>,
    count: Cell<Count>,
    /// The size of the messages counted.
    bytes: Cell<u64>,
    told: Cell<Option<Instant>>,
}

/// The other server, which may be away for as long as it likes.
struct Patient<'r, R> {
    remote: R,
    run: &'r Run<'r>,
    pause: Duration,
}

impl<R: Remote> Remote for Patient<'_, R> {
    fn ask(
        &mut self,
        ask: Ask<'_>,
        take: &mut dyn FnMut(&[u8]) -> Result<(), outbound_http::Error>,
    ) -> Result<(), copying::Error> {
        self.remote.ask(ask, take)?;
        self.pause = PAUSE;
        Ok(())
    }
    fn wait(&mut self) -> Result<(), copying::Error> {
        // Whether the store hears of it changes nothing.
        let _ = self.run.tell(None, WAITING, true);
        self.run
            .rest(&mut self.pause)
            .map_err(|_| copying::Error::Ending)
    }
}

impl Copy<'_> {
    /// Copy what is not here yet of the account that `remote` signs in to at
    /// `session`.
    pub fn run(&self, remote: impl Remote, session: &str) -> Result<Count, Halt> {
        let run = Run {
            copy: *self,
            count: Cell::default(),
            bytes: Cell::default(),
            told: Cell::default(),
        };
        let done = run.passes(remote, session);
        let state = match done {
            Ok(Count { failed: 0, .. }) => COMPLETE,
            Ok(_) => PART,
            Err(halt) => match halt.state() {
                Some(state) => state,
                None => return done,
            },
        };
        match run.patiently(|| run.tell(None, state, false)) {
            // The answer to the first telling was lost, or the owner was
            // faster.
            Ok(()) | Err(Halt::Closed) => done,
            Err(halt) => done.and(Err(halt)),
        }
    }
}

impl Run<'_> {
    fn passes(&self, remote: impl Remote, session: &str) -> Result<Count, Halt> {
        let mut room = Room::new(self.copy.store.budget)?;
        let patient = Patient {
            remote,
            run: self,
            pause: PAUSE,
        };
        let mut source = Source::open(patient, session, &mut room)?;
        self.patiently(|| self.tell(Some(source.account()), COPYING, true))?;
        // What is deleted or gets another time there meanwhile moves the
        // list, so a message may slip through the first pass. One that slips
        // through both waits for the next run, and is not taken for deleted:
        // the list alone never says that.
        for _ in 0..2 {
            self.count.set(Count::default());
            self.bytes.set(0);
            self.pass(&mut source, &mut room)?;
        }
        Ok(self.count.get())
    }
    fn job(&self) -> Instant {
        Instant::now() + STEP
    }

    /// Wait for `pause`, longer each time.
    fn rest(&self, pause: &mut Duration) -> Result<(), Halt> {
        if !(self.copy.wait)(*pause) {
            return Err(Halt::Ending);
        }
        *pause = PAUSE_MAX.min(*pause * 2);
        Ok(())
    }

    /// Do `step` as soon as the store lets it.
    fn patiently<V>(&self, mut step: impl FnMut() -> Result<V, Error>) -> Result<V, Halt> {
        let mut pause = PAUSE;
        loop {
            match step() {
                Err(Error::Busy | Error::Deadline) => self.rest(&mut pause)?,
                done => return Ok(done?),
            }
        }
    }

    /// Say in the store how far the copy is.
    fn tell(&self, remote: Option<&str>, state: &str, running: bool) -> Result<(), Error> {
        let count = self.count.get();
        let mut entropy = SystemEntropy::try_new()?;
        let job = self.job();
        let mut db = self.copy.store.connect(Role::Copy, job, &mut entropy)?;
        let args = [
            Value::Bytes(self.copy.account.as_bytes()),
            Value::Uint(self.copy.run),
            remote.map_or(Value::Null, Value::Text),
            Value::Text(state),
            Value::Uint(count.there),
            Value::Uint(count.here),
            Value::Uint(count.failed),
            Value::Uint(self.bytes.get()),
            // Nothing is deleted yet.
            Value::Uint(0),
            Value::Bool(running),
            Value::Bytes(self.copy.epoch.as_bytes()),
        ]
        .map(Arg::Value);
        let statement = db.statement("copy_seen").ok_or(Error::Corrupt)?;
        let call = CallIn {
            statement,
            args: &args,
        };
        // It says the same if it is told again.
        db.publish(&[call], until(job), |_, _| ())
            .map_err(refusal)?;
        self.told.set(Some(Instant::now()));
        Ok(())
    }

    /// The same, now and then.
    fn moving(&self) -> Result<(), Halt> {
        let recent = |told: Instant| told.elapsed() < TELL;
        if self.told.get().is_some_and(recent) {
            return Ok(());
        }
        match self.tell(None, COPYING, true) {
            Ok(()) | Err(Error::Busy | Error::Deadline) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn add(&self, there: u64, here: u64, failed: u64) {
        let count = self.count.get();
        self.count.set(Count {
            there: count.there + there,
            here: count.here + here,
            failed: count.failed + failed,
        });
    }

    /// One pass over the folders and messages there.
    fn pass(&self, source: &mut Source<impl Remote>, room: &mut Room<'_>) -> Result<(), Halt> {
        use copying::Error as There;
        self.folders(source)?;
        let (mut mark, mut limit) = (Mark::default(), PAGE);
        loop {
            let (page, next) = match source.page(mark, limit, room) {
                Ok(page) => page,
                Err(There::Away) => {
                    source.wait()?;
                    continue;
                }
                // Come to the one that cannot be read, or is too long.
                Err(There::Answer("message" | "length")) if limit > 1 => {
                    limit /= 2;
                    continue;
                }
                Err(There::Answer("message")) => {
                    self.add(1, 0, 1);
                    mark = mark.skip();
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let Some(next) = next else {
                return Ok(());
            };
            mark = next;
            limit = PAGE.min(limit * 2);
            let mut ids = BudgetVec::new(self.copy.store.budget).map_err(|_| Error::Capacity)?;
            for message in &page {
                ids.try_push(message.id).map_err(|_| Error::Capacity)?;
            }
            let noted = self.patiently(|| self.read(|db, _| self.noted(db, EMAIL, &ids)))?;
            for (message, noted) in page.iter().zip(&noted) {
                let size = message.size as u64;
                self.bytes.set(self.bytes.get().saturating_add(size));
                match noted {
                    Some(_) => self.add(1, 1, 0),
                    None => self.message(source, message)?,
                }
                self.moving()?;
            }
        }
    }

    /// Copy a message that is not here.
    fn message(&self, source: &mut Source<impl Remote>, message: &Message<'_>) -> Result<(), Halt> {
        use copying::Error as There;
        let budget = self.copy.store.budget;
        let bytes = source.body(message, budget);
        let own = |bytes: &[u8]| copying::message_id(bytes, self.job());
        let (bytes, own) = match bytes.and_then(|bytes| Ok((own(&bytes)?, bytes))) {
            Ok((own, bytes)) => (bytes, own),
            // It was deleted there since it was listed.
            Err(There::Gone) => return Ok(()),
            Err(There::Answer(_) | There::Capacity) => {
                self.add(1, 0, 1);
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let content = Content::of(&bytes)?;
        let put = || self.patiently(|| self.put(message, content, own.as_deref()));
        let done = match put() {
            // One of its folders is new there, or was deleted here.
            Ok(false) => self.folders(source).and_then(|()| put()),
            done => done,
        };
        match done {
            Ok(true) => self.add(1, 1, 0),
            Ok(false) | Err(Halt::Store(Error::Capacity)) => self.add(1, 0, 1),
            Err(halt) => return Err(halt),
        }
        Ok(())
    }

    /// Store a message, unless it is here by now. False says that one of its
    /// folders is not.
    fn put(
        &self,
        message: &Message<'_>,
        content: Content<'_>,
        own: Option<&str>,
    ) -> Result<bool, Error> {
        let Copy { store, account, .. } = self.copy;
        let mut entropy = SystemEntropy::try_new()?;
        let job = self.job();
        let mut ids = [[0; 16]; 3];
        for id in &mut ids {
            entropy.fill(id)?;
        }
        let [email, blob, new] = ids;
        let mut places = BudgetVec::new(store.budget).map_err(|_| Error::Capacity)?;
        for folder in message.folders().take(TOGETHER) {
            places.try_push(folder).map_err(|_| Error::Capacity)?;
        }
        let whole = message.folders().len().max(message.keywords().len()) <= TOGETHER;
        let state = if whole { message.state() } else { Ok([0; 32]) };
        let state = state.map_err(|_| Error::Capacity)?;
        if places.is_empty() {
            return Ok(false);
        }
        let mut db = store.connect(Role::Copy, job, &mut entropy)?;
        let sent = upload(&mut db, (content.bytes, &content.digest), job, |_| Ok(()))?;
        loop {
            let found = self.read_with(&mut db, |db, last| {
                if self.one(db, EMAIL, message.id)?.is_some() {
                    return Ok(Found::Here);
                }
                let thread = match self.one(db, THREAD, message.thread)? {
                    Some(noted) if self.has_thread(db, &noted.object, last)? => Some(noted.object),
                    _ => None,
                };
                let mut objects = BudgetVec::new(store.budget).map_err(|_| CAPACITY)?;
                for noted in self.noted(db, FOLDER, &places)?.iter().flatten() {
                    objects.try_push(noted.object).map_err(|_| CAPACITY)?;
                }
                let mut here = 0;
                folders(db, "mailbox_list", account, |row| {
                    here += usize::from(objects.contains(&id(row, 0)?));
                    Ok(())
                })?;
                if here != places.len() {
                    return Ok(Found::NoFolder);
                }
                Ok(Found::Not {
                    last,
                    thread,
                    objects,
                })
            })?;
            let (last, thread, objects) = match found {
                Found::Here => return Ok(true),
                Found::NoFolder => return Ok(false),
                Found::Not {
                    last,
                    thread,
                    objects,
                } => (last, thread, objects),
            };
            let mut calls = Calls::new(store.budget, Some(&sent))?;
            let thread_id = thread.as_ref().unwrap_or(&new);
            let values = [
                Value::Bytes(&email),
                Value::Bytes(thread_id),
                Value::Bool(thread.is_none()),
                Value::Bytes(&blob),
                calls.content()?,
                Value::Uint(content.bytes.len() as u64),
                Value::Bytes(&content.digest),
                Value::Time(message.received),
                own.map_or(Value::Null, Value::Text),
            ];
            calls.add("copy_email", &values)?;
            // Its flags come first, as they say how its folders count it.
            for keyword in message.keywords().take(TOGETHER) {
                calls.id(&email)?;
                calls.add("keywords_add", &[Value::Text(keyword)])?;
            }
            for folder in &objects {
                calls.id(&email)?;
                calls.add("memberships_add", &[Value::Bytes(folder)])?;
            }
            for folder in &objects {
                calls.id(folder)?;
            }
            // The changes 0 and 1 are the message's and its thread's.
            calls.add("mailboxes_touch", &[Value::Uint(2)])?;
            let digest = Some(&content.digest);
            note(&mut calls, EMAIL, message.id, &email, &state, digest)?;
            let thread = message.thread;
            note(&mut calls, THREAD, thread, thread_id, &[0; 32], None)?;
            if self.publish(&mut db, last, &calls, job)? {
                return Ok(true);
            }
        }
    }

    /// Write `calls` as the account's change after `last`. False says that
    /// there was another one first. [`Error::Busy`] may have written them.
    fn publish(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        last: u64,
        calls: &Calls<'_>,
        job: Instant,
    ) -> Result<bool, Error> {
        let Copy {
            store,
            account,
            epoch,
            run,
            ..
        } = self.copy;
        let next = last.checked_add(1).ok_or(Error::Capacity)?;
        let begin = [
            Value::Bytes(account.as_bytes()),
            Value::Uint(last),
            Value::Uint(run),
            Value::Bytes(epoch.as_bytes()),
        ]
        .map(Arg::Value);
        let head = ("copy_begin", begin.as_slice());
        match calls.publish(db, account, next, head, until(job))? {
            Ok(()) => Ok(true),
            Err(Refused::Aborted {
                reason: AbortReason::Constraint(abort::STALE),
                ..
            }) => Ok(false),
            Err(Refused::Unknown { pending, .. }) => {
                let mut entropy = SystemEntropy::try_new()?;
                match store.settle(&pending, job, &mut entropy) {
                    Ok(()) => Ok(true),
                    // Trying again begins with looking whether it is here.
                    Err(Stop::Again | Stop::Unknown) => Err(Error::Busy),
                    Err(Stop::Refused(error)) => Err(error),
                }
            }
            Err(error) => Err(refusal(error)),
        }
    }

    /// Read the account in one snapshot. `read` gets its last change.
    fn read<V>(
        &self,
        read: impl FnOnce(&mut Writer<'_, RoleSocket>, u64) -> Result<V, snapshot::Error>,
    ) -> Result<V, Error> {
        let mut entropy = SystemEntropy::try_new()?;
        let store = self.copy.store;
        let mut db = store.connect(Role::Copy, self.job(), &mut entropy)?;
        self.read_with(&mut db, read)
    }

    fn read_with<V>(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        read: impl FnOnce(&mut Writer<'_, RoleSocket>, u64) -> Result<V, snapshot::Error>,
    ) -> Result<V, Error> {
        at_epoch(db, self.copy.epoch, |db| {
            let last = sequence(db, self.copy.account)?;
            read(db, last)
        })
    }

    /// What was noted of each of these ids there.
    fn noted(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        kind: u64,
        sources: &[&str],
    ) -> Result<BudgetVec<Option<Noted>>, snapshot::Error> {
        let budget = self.copy.store.budget;
        let mut all = BudgetVec::filled(budget, sources.len(), None).map_err(|_| CAPACITY)?;
        // As many as the store takes in one list.
        for (sources, all) in sources.chunks(256).zip(all.chunks_mut(256)) {
            let mut values = BudgetVec::new(budget).map_err(|_| CAPACITY)?;
            for source in sources {
                values.try_push(Value::Text(source)).map_err(|_| CAPACITY)?;
            }
            let args = [
                Arg::Value(Value::Bytes(self.copy.account.as_bytes())),
                Arg::Value(Value::Uint(kind)),
                Arg::Array(&values),
            ];
            let most = (sources.len(), 1);
            snapshot::known(db, "copied_rows", &args, most, |row| {
                let (Some(Value::Text(source)), Some(Value::Bytes(state))) =
                    (row.get(0), row.get(2))
                else {
                    return Err(snapshot::Error::Integrity);
                };
                let noted = Noted {
                    object: id(row, 1)?,
                    state: state.try_into().map_err(|_| snapshot::Error::Integrity)?,
                };
                for (asked, found) in sources.iter().zip(all.iter_mut()) {
                    if *asked == source {
                        *found = Some(noted);
                    }
                }
                Ok(())
            })?;
        }
        Ok(all)
    }

    fn one(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        kind: u64,
        source: &str,
    ) -> Result<Option<Noted>, snapshot::Error> {
        let all = self.noted(db, kind, &[source])?;
        Ok(all.first().copied().flatten())
    }

    fn has_thread(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        thread: &Id,
        last: u64,
    ) -> Result<bool, snapshot::Error> {
        let account = Value::Bytes(self.copy.account.as_bytes());
        let args = [account, Value::Bytes(thread)].map(Arg::Value);
        let found = singleton(db, "thread_state", &args, |row| {
            sequence_within(row, 0, last)
        })?;
        Ok(found.is_some())
    }
}

const CAPACITY: snapshot::Error = snapshot::Error::Capacity;

/// What of a message is here.
enum Found {
    Here,
    NoFolder,
    Not {
        last: u64,
        thread: Option<Id>,
        objects: BudgetVec<Id>,
    },
}

/// Note what an id there is here. A message's bytes have the digest
/// `content`.
fn note<'a>(
    calls: &mut Calls<'a>,
    kind: u64,
    source: &'a str,
    object: &'a Id,
    state: &'a [u8; 32],
    content: Option<&'a [u8; 32]>,
) -> Result<(), Error> {
    let values = [
        Value::Uint(kind),
        Value::Text(source),
        Value::Bytes(object),
        Value::Bytes(state),
        content.map_or(Value::Null, |digest| Value::Bytes(digest)),
    ];
    calls.add("copied_put", &values)
}
