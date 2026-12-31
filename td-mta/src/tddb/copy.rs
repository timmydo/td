//! Copying an account from another server (SERVER.md, "Moving an account
//! in"). What there is, is listed afresh each time and compared with the rows
//! of `copied`; one Txn stores a message and its row. So a run that is cut
//! off anywhere goes on with the next one, and nothing is copied twice.
use super::{
    change::{Calls, Id},
    emails::Ids,
    publish::{refusal, until, upload, Content, Stop},
    service::{at_epoch, folders, id, known_sequence, sequence_within, Store},
    RoleSocket,
};
use crate::{
    copying::{self, Ask, Batch, Mark, Message, Remote, Room, Source},
    format::key::MAX_ANCHOR_BYTES,
    ids::{AccountId, StoreEpoch},
    outbound_http,
    ports::Error,
};
use std::{
    cell::{Cell, RefCell},
    time::{Duration, Instant},
};
use td_alloc::{Budget, BudgetMap, BudgetString, BudgetVec};
use td_crypto::{Entropy, SystemEntropy};
use td_db_client::wire::{AbortReason, Arg, CallIn};
use td_db_types::Value;
use td_mta_schema::{
    abort,
    snapshot::{self, singleton},
    write::{Failure as Refused, Role, Writer},
};

mod amend;
pub mod desk;
mod folders;
mod gone;
mod remote;
mod report;
mod rows;
#[cfg(test)]
pub(super) mod tests;
use amend::Here;
use report::{Known, Place, Report, Why};
pub use rows::{Row, Terms, Whole};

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
/// How often a run goes over the list there: twice, and again while the
/// other server counts more messages than it listed. A list from which mail
/// is deleted all the time gets no better by more of them, and what it did
/// not show is said.
const PASSES: usize = 4;
/// How often the store is told how far a copy is, at least while it moves.
const TELL: Duration = Duration::from_secs(5);

/// How many flags and folders of a message are stored or changed in one Txn.
/// The others follow in the next.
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
    pub space: Space,
    /// The other server no longer counts for what is here already: only
    /// what never came here is added, and nothing else is done.
    pub only_new: bool,
    /// Wait for so long. False says that the run is to end.
    pub wait: &'a dyn Fn(Duration) -> bool,
    /// Whether the clock may be written into the store. While it may not the
    /// run writes nothing, and `wait` ends it.
    pub usable: &'a dyn Fn() -> bool,
}

/// The room for what the store grows by.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Space {
    /// By how many bytes it may grow.
    pub store: u64,
    /// How many the disk has left, and how many of these a backup takes now,
    /// which is as long as the store.
    pub free: u64,
    pub backup: u64,
}

impl Space {
    #[cfg(test)]
    pub(crate) const ANY: Self = Self {
        store: u64::MAX,
        free: u64::MAX,
        backup: 0,
    };

    /// Why there is none for `need` more, if so.
    fn refuses(self, need: u64) -> Option<Halt> {
        if need == 0 {
            return None;
        }
        if need > self.store {
            return Some(Halt::Full);
        }
        // The backup grows by as much.
        let takes = self.backup.saturating_add(need.saturating_mul(2));
        let short = takes.saturating_sub(self.free);
        (short > 0).then_some(Halt::Room(short))
    }
}

/// What one pass over the list there found, and the comparison behind it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Count {
    /// The messages there, and those of them that are here.
    pub there: u64,
    pub here: u64,
    /// Those that were copied and then deleted here.
    pub deleted: u64,
    /// Those that cannot be copied.
    pub failed: u64,
    /// The messages that are here without something that they have there,
    /// and the folders that are not the same here.
    pub less: u64,
    /// Those that the other server counts, and that were neither copied nor
    /// failed: it did not list them. None if nobody knows.
    pub unseen: Option<u64>,
}

impl Count {
    /// What the store keeps of a run that came to its end.
    fn state(self) -> &'static str {
        match self {
            Self {
                failed: 0,
                unseen: Some(0),
                less,
                ..
            } if less > 0 => LESS,
            Self {
                failed: 0,
                unseen: Some(0),
                ..
            } => COMPLETE,
            _ => PART,
        }
    }
}

/// Why a copy ended before its end.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Halt {
    /// It is to end now, and goes on when it is run again.
    Ending,
    /// It was ended by the operator, or never opened.
    Closed,
    /// The disk is too small by so many bytes for what is not here yet and a
    /// backup of it. Nothing was copied.
    Room(u64),
    /// The store may not get as long as it would. Nothing was copied.
    Full,
    There(copying::Error),
    Store(Error),
}

// The store knows the first four, and takes no other while a run goes on.
const COUNTING: &str = fits("adding up what is there");
const COPYING: &str = fits("copying");
const AGAIN: &str = fits("looking for what is left");
const WAITING: &str = fits("waiting for the other server");
const COMPLETE: &str = fits("complete");
const LESS: &str = fits("complete, see the report");
const PART: &str = fits("not complete, see the report");
const ASKS: &str = fits("asks before moving to the Trash");

/// What `copies.state` holds.
const STATE: usize = 32;

/// A state that does not compile if it is too long for the store.
const fn fits(state: &str) -> &str {
    assert!(state.len() <= STATE);
    state
}

impl Halt {
    /// What the store keeps of it, if a person has to do something first.
    fn state(self, text: &mut [u8; STATE]) -> Option<&str> {
        use copying::Error as There;
        Some(match self {
            Self::Ending | Self::Closed => return None,
            Self::Room(short) => {
                // Rounded up, and never longer than what fits.
                let short = short.div_ceil(1 << 20);
                let text = td_alloc::format_into(text, format_args!("no room: {short} MiB more"));
                text.unwrap_or(const { fits("no room") })
            }
            Self::Full => const { fits("more than the store may hold") },
            Self::There(There::SignIn) => const { fits("sign-in refused") },
            Self::There(There::Gone) => const { fits("address not found") },
            Self::There(There::Answer("calls")) => const { fits("takes one call at a time") },
            Self::There(There::Answer("folders")) => {
                const { fits("has more folders than it lists") }
            }
            Self::There(_) => const { fits("answer not understood") },
            // The epoch is checked first, and `tell` then fails as well.
            Self::Store(Error::Conflict) => const { fits("another account than before") },
            Self::Store(_) => const { fits("failed") },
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

/// What the store may need for a message beside its bytes: its rows and
/// what the search knows of it. Its words take less than its text.
const ROWS: u64 = 8 << 10;

/// What the list there shows next.
enum Listed<'a> {
    Page(&'a [Message<'a>]),
    /// One of which only the id is known, and why.
    Not(&'a str, copying::Error),
}

/// What was noted of an id there.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Noted {
    object: Id,
    state: [u8; 32],
}

/// What a folder there is here.
enum Is {
    /// The one with this id, unless that was deleted here.
    At(Id),
    /// Nothing, as the account has as many folders as it may have.
    None,
    /// Nothing yet, for want of memory. The next run may make it.
    Later,
}

/// A folder there.
struct Home {
    is: Is,
    /// Its name here, or if it is not here its name there.
    name: BudgetString,
    /// The id there of the one that it lies in.
    outer: Option<BudgetString>,
    /// How many messages are in it there and here, if it was deleted here.
    held: Cell<u64>,
}

/// The folders that were listed last, by their ids there. Whatever else a
/// message names is no folder.
type Homes = BudgetMap<BudgetString, Home>;

/// The folders that are here.
struct Present {
    /// In order.
    ids: BudgetVec<Id>,
    inbox: Option<Id>,
    trash: Option<Id>,
}

impl Present {
    fn new(budget: &Budget) -> Result<Self, td_alloc::BudgetError> {
        Ok(Self {
            ids: BudgetVec::new(budget)?,
            inbox: None,
            trash: None,
        })
    }
    fn has(&self, id: &Id) -> bool {
        self.ids.binary_search(id).is_ok()
    }
    /// The folder here that `id` there is, and its name.
    fn home<'h>(&self, homes: &'h Homes, id: &str) -> Option<(&'h Id, &'h str)> {
        let home = homes.get(id)?;
        match &home.is {
            Is::At(id) if self.has(id) => Some((id, &home.name)),
            Is::At(_) | Is::None | Is::Later => None,
        }
    }
    /// The nearest folder here around the one that `id` there is, and its
    /// name.
    fn near<'h>(&self, homes: &'h Homes, id: &str) -> Option<(&'h Id, &'h str)> {
        let outer = |id: &str| homes.get(id)?.outer.as_deref();
        // None lies in itself.
        std::iter::successors(outer(id), |id| outer(id)).find_map(|id| self.home(homes, id))
    }
}

/// Where a message belongs here.
struct Places {
    /// In order.
    ids: BudgetVec<Id>,
    /// Whether these are its own folders. Else it is in none that is here,
    /// and they are the nearest or the inbox.
    are_own: bool,
}

/// What a run knows. Nothing in it grows with the number of messages but the
/// lines of the report, which have a bound of their own.
struct Run<'a> {
    copy: Copy<'a>,
    count: Cell<Count>,
    /// The size of the messages counted.
    bytes: Cell<u64>,
    told: Cell<Option<Instant>>,
    /// Whether it did something since then. No number shows that a pass goes
    /// over what the one before did.
    moved: Cell<bool>,
    homes: RefCell<Homes>,
    /// The folders here, as they were seen last.
    present: RefCell<Present>,
    /// What the last comparison said, if its numbers agree.
    said: Cell<Option<gone::Said>>,
    /// Whether the owner has to agree that so many go to the Trash.
    asks: Cell<bool>,
    /// How many of them are not the same here.
    odd: Cell<u64>,
    /// Those that this run made, or tried to.
    made: RefCell<BudgetVec<Id>>,
    /// The state while the run goes on, and what the pass before counted,
    /// below which no number falls until a pass has come to its end.
    moves: Cell<(&'static str, Count, u64)>,
    gone: RefCell<Report>,
    folders: RefCell<Report>,
    messages: RefCell<Report>,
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
        self.remote.ask(ask, take)
    }
    fn answered(&mut self) {
        self.pause = PAUSE;
    }
    fn wait(&mut self) -> Result<(), copying::Error> {
        // Whether the store hears of it changes nothing.
        let _ = self.run.tell(None, WAITING, true);
        self.run
            .rest(&mut self.pause)
            .map_err(|_| copying::Error::Ending)
    }
}

/// A test learns here why a run waits: the other server may be away too.
#[cfg(test)]
use tests::store_said;
#[cfg(not(test))]
const fn store_said(_: Error) {}

impl Copy<'_> {
    /// Copy what is not here yet of the account that `remote` signs in to at
    /// `session`, or say in the store why there is no way there.
    pub fn run(
        &self,
        remote: Result<impl Remote, copying::Error>,
        session: &str,
    ) -> Result<Count, Halt> {
        let run = Run::new(*self).map_err(|_| Error::Capacity)?;
        let mut done = remote
            .map_err(Halt::from)
            .and_then(|remote| run.passes(remote, session));
        // One that did not come to its end leaves the report of the last that
        // did. Its state says why.
        if let Ok(count) = done {
            done = run.patiently(|| run.keep(run.state(count))).and(done);
        }
        let mut text = [0; STATE];
        let ended = match done {
            Ok(count) => Some(run.state(count)),
            Err(halt) => halt.state(&mut text),
        };
        let Some(ended) = ended else {
            return done;
        };
        match run.patiently(|| run.tell(None, ended, false)) {
            // The answer to the first telling was lost, or the owner was
            // faster.
            Ok(()) | Err(Halt::Closed) => done,
            Err(Halt::Ending) => Err(Halt::Ending),
            Err(halt) => done.and(Err(halt)),
        }
    }
}

impl<'a> Run<'a> {
    fn new(copy: Copy<'a>) -> Result<Self, td_alloc::BudgetError> {
        let budget = copy.store.budget;
        Ok(Self {
            copy,
            count: Cell::default(),
            bytes: Cell::default(),
            told: Cell::default(),
            moved: Cell::default(),
            homes: RefCell::new(BudgetMap::new(budget)?),
            present: RefCell::new(Present::new(budget)?),
            said: Cell::default(),
            asks: Cell::default(),
            odd: Cell::default(),
            made: RefCell::new(BudgetVec::new(budget)?),
            moves: Cell::new((COUNTING, Count::default(), 0)),
            gone: RefCell::new(Report::new(budget)?),
            folders: RefCell::new(Report::new(budget)?),
            messages: RefCell::new(Report::new(budget)?),
        })
    }
}

impl Run<'_> {
    fn passes(&self, remote: impl Remote, session: &str) -> Result<Count, Halt> {
        use copying::Error as There;
        let mut room = Room::new(self.copy.store.budget)?;
        let patient = Patient {
            remote,
            run: self,
            pause: PAUSE,
        };
        let mut source = Source::open(patient, session, &mut room)?;
        self.patiently(|| self.tell(Some(source.account()), COUNTING, true))?;
        self.measure(&mut source, &mut room)?;
        // What is deleted or gets another time there meanwhile moves the
        // list, so a message may slip through a pass. One that slips through
        // all of them waits for the next run, and is not taken for deleted:
        // the list alone never says that.
        for pass in 1..=PASSES {
            if self.count.get() != Count::default() {
                self.moves.set((AGAIN, self.count.get(), self.bytes.get()));
            }
            self.count.set(Count::default());
            self.bytes.set(0);
            self.messages
                .try_borrow_mut()
                .map_err(|_| Error::Busy)?
                .clear();
            for home in self.homes.try_borrow().map_err(|_| Error::Busy)?.values() {
                home.held.set(0);
            }
            self.pass(&mut source, &mut room)?;
            if pass > 1 && self.compare(&mut source, &mut room)? {
                break;
            }
        }
        if let Some(said) = self.said.take().filter(|_| !self.copy.only_new) {
            match self.follow_gone(&mut source, &mut room, said) {
                Err(Halt::There(There::Answer(_) | There::Capacity))
                | Err(Halt::Store(Error::Capacity)) => {
                    let mut report = self.messages.try_borrow_mut().map_err(|_| Error::Busy)?;
                    report.line(format_args!(
                        "the other server did not say of each message whether it still has it, \
                         or there was no memory for that: some that were deleted there may not \
                         be in the Trash here"
                    ));
                    self.less(1);
                }
                done => done?,
            }
        }
        // The last pass has the right numbers, also where they are lower.
        self.moves.set((AGAIN, Count::default(), 0));
        self.deleted()?;
        Ok(self.count())
    }
    fn count(&self) -> Count {
        let count = self.count.get();
        Count {
            less: count.less + self.odd.get(),
            ..count
        }
    }
    /// Count what is not the same here, which the report names.
    fn less(&self, more: u64) {
        let count = self.count.get();
        self.count.set(Count {
            less: count.less + more,
            ..count
        });
    }

    /// What the store keeps of a run that came to its end.
    fn state(&self, count: Count) -> &'static str {
        if self.asks.get() {
            ASKS
        } else {
            count.state()
        }
    }
    fn job(&self) -> Instant {
        Instant::now() + STEP
    }

    /// Asked before each time that the store is written, which keeps the
    /// time of that for good.
    fn clock(&self) -> Result<(), Error> {
        if (self.copy.usable)() {
            Ok(())
        } else {
            Err(Error::Busy)
        }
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
                Err(error @ (Error::Busy | Error::Deadline)) => {
                    store_said(error);
                    self.rest(&mut pause)?;
                }
                done => return Ok(done?),
            }
        }
    }

    /// Say in the store how far the copy is.
    fn tell(&self, remote: Option<&str>, state: &str, running: bool) -> Result<(), Error> {
        let (count, (_, before, all)) = (self.count.get(), self.moves.get());
        let failed = |count: Count| count.failed + count.unseen.unwrap_or(0);
        let args = [
            Value::Bytes(self.copy.account.as_bytes()),
            Value::Uint(self.copy.run),
            remote.map_or(Value::Null, Value::Text),
            Value::Text(state),
            Value::Uint(count.there.max(before.there)),
            Value::Uint(count.here.max(before.here)),
            Value::Uint(failed(count).max(failed(before))),
            Value::Uint(self.bytes.get().max(all)),
            Value::Bool(self.moved.get()),
            Value::Bool(running),
            Value::Bytes(self.copy.epoch.as_bytes()),
        ]
        .map(Arg::Value);
        // It says the same if it is told again.
        self.say("copy_seen", &args)?;
        self.told.set(Some(Instant::now()));
        self.moved.set(false);
        Ok(())
    }

    /// Write the one statement `name`.
    fn say(&self, name: &str, args: &[Arg<'_>]) -> Result<(), Error> {
        let mut entropy = SystemEntropy::try_new()?;
        let job = self.job();
        let mut db = self.copy.store.connect(Role::Copy, job, &mut entropy)?;
        let statement = db.statement(name).ok_or(Error::Corrupt)?;
        self.clock()?;
        db.publish(&[CallIn { statement, args }], until(job), |_, _| ())
            .map_err(refusal)
    }

    /// The same as `tell`, now and then, after each thing that was done.
    fn moving(&self) -> Result<(), Halt> {
        self.moved.set(true);
        let recent = |told: Instant| told.elapsed() < TELL;
        if self.told.get().is_some_and(recent) {
            return Ok(());
        }
        match self.tell(None, self.moves.get().0, true) {
            Ok(()) | Err(Error::Busy | Error::Deadline | Error::Capacity) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Keep in the store what the run found, which ended as `state` says.
    fn keep(&self, state: &str) -> Result<(), Error> {
        let Copy {
            store,
            account,
            epoch,
            run,
            ..
        } = self.copy;
        let count = self.count();
        let folders = self.folders.try_borrow().map_err(|_| Error::Busy)?;
        let messages = self.messages.try_borrow().map_err(|_| Error::Busy)?;
        let gone = self.gone.try_borrow().map_err(|_| Error::Busy)?;
        let mut text = BudgetString::new(store.budget).map_err(|_| Error::Capacity)?;
        let Count {
            there,
            here,
            failed,
            less,
            deleted,
            unseen,
        } = count;
        let unseen = Known(unseen);
        let head = format_args!(
            "{state}\n{there} messages there\n{here} of them are here\n\
             {deleted} of them were deleted here\n\
             {failed} could not be copied\n\
             {unseen} more are there, and not in the list that the other server gives\n\
             {less} messages and folders are not the same here\n"
        );
        let moved = if self.copy.only_new {
            "the account has moved here: what is here already was not compared with what is there\n"
        } else {
            ""
        };
        report::write(
            &mut text,
            format_args!("{head}{moved}{gone}{folders}{messages}"),
        )?;
        let content = Content::of(text.as_bytes())?;
        let mut entropy = SystemEntropy::try_new()?;
        let job = self.job();
        let mut db = store.connect(Role::Copy, job, &mut entropy)?;
        let sent = upload(&mut db, (content.bytes, &content.digest), job, |_| Ok(()))?;
        let args = [
            Value::Bytes(account.as_bytes()),
            Value::Uint(run),
            Value::Blob(&sent),
            Value::Bytes(epoch.as_bytes()),
        ]
        .map(Arg::Value);
        let statement = db.statement("copy_report_put").ok_or(Error::Corrupt)?;
        let call = CallIn {
            statement,
            args: &args,
        };
        self.clock()?;
        // It is the same if it is written again.
        db.publish(&[call], until(job), |_, _| ())
            .map_err(refusal)?;
        Ok(())
    }

    /// Say what came of the folders that were deleted here.
    fn deleted(&self) -> Result<(), Error> {
        let mut report = self.folders.try_borrow_mut().map_err(|_| Error::Busy)?;
        let homes = self.homes.try_borrow().map_err(|_| Error::Busy)?;
        let present = self.present.try_borrow().map_err(|_| Error::Busy)?;
        for (id, home) in homes.iter() {
            let (Is::At(_), None) = (&home.is, present.home(&homes, id)) else {
                continue;
            };
            let near = present.near(&homes, id).map(|(_, name)| name);
            report.line(format_args!(
                "the folder {:?} was deleted here, and is not made again: {} messages that are \
                 in it there are elsewhere here, and what is new in it goes to {}",
                &*home.name,
                home.held.get(),
                report::Near(near)
            ));
        }
        Ok(())
    }

    /// Where a message belongs that is copied, if these are the folders here:
    /// in its own. If none of those is here, in the nearest one around each,
    /// else in the inbox. These are at most `most`.
    fn places(
        &self,
        message: &Message<'_>,
        present: &Present,
        most: usize,
    ) -> Result<Places, Error> {
        let homes = self.homes.try_borrow().map_err(|_| Error::Busy)?;
        let mut ids = BudgetVec::new(self.copy.store.budget).map_err(|_| Error::Capacity)?;
        let own = message.folders().filter_map(|id| present.home(&homes, id));
        for (id, _) in own.take(most) {
            ids.try_push(*id).map_err(|_| Error::Capacity)?;
        }
        let are_own = !ids.is_empty();
        if !are_own {
            for (id, _) in message.folders().filter_map(|id| present.near(&homes, id)) {
                if ids.len() < most && !ids.contains(id) {
                    ids.try_push(*id).map_err(|_| Error::Capacity)?;
                }
            }
            if ids.is_empty() {
                let inbox = present.inbox.ok_or(Error::Corrupt)?;
                ids.try_push(inbox).map_err(|_| Error::Capacity)?;
            }
        }
        ids.sort_unstable();
        Ok(Places { ids, are_own })
    }

    /// Whether nothing changed there since a message was `noted`. What was
    /// deleted here changes nothing there. One that was moved there out of
    /// the very place that new mail of its folder goes to looks the same: it
    /// is in its place, and no receipt tells the two apart.
    fn is_as_noted(&self, message: &Message<'_>, noted: &Noted) -> Result<bool, Error> {
        let state = |ids: &[Id]| {
            let flags = message.keywords().take(amend::FLAGS);
            copying::message_state(ids, flags, false).map_err(|_| Error::Capacity)
        };
        let present = self.present.try_borrow().map_err(|_| Error::Busy)?;
        let places = self.places(message, &present, amend::FOLDERS)?;
        if state(&places.ids)? == noted.state {
            return Ok(true);
        }
        let homes = self.homes.try_borrow().map_err(|_| Error::Busy)?;
        let mut ids = BudgetVec::new(self.copy.store.budget).map_err(|_| Error::Capacity)?;
        let was = message.folders().filter_map(|id| match homes.get(id)?.is {
            Is::At(id) => Some(id),
            Is::None | Is::Later => None,
        });
        for id in was.take(amend::FOLDERS) {
            ids.try_push(id).map_err(|_| Error::Capacity)?;
        }
        ids.sort_unstable();
        Ok(state(&ids)? == noted.state)
    }

    /// Make a message that was copied what it is there now, and say what is
    /// here then. It goes only to folders that are its own: if none of these
    /// is here, it stays where it is, but not in the Trash.
    fn follow(&self, message: &Message<'_>, noted: Noted, looked: bool) -> Result<Here, Halt> {
        let follow = || {
            // Else it would leave a folder that is only not known yet.
            if self.is_early(message, looked)? {
                return Ok(Here::Unsure);
            }
            if self.is_as_noted(message, &noted)? {
                return Ok(Here::As);
            }
            // A server that lists only some of its folders, or gives a
            // message without its flags, does not say that they are gone.
            let keeps = self.is_new(message)?;
            let folders = |present: &Present, held: &[Id]| {
                let places = self.places(message, present, amend::FOLDERS)?;
                // It was deleted there, and is there again.
                let is_back = present.trash.is_some_and(|trash| held == [trash]);
                Ok((places.are_own || is_back && !keeps).then_some(places.ids))
            };
            let wish = amend::Wish {
                folders: &folders,
                keeps,
                flags: message.has_flags().then_some(message),
            };
            self.amend(message.id, noted, &wish)
        };
        match self.patiently(follow) {
            // It is here, whether or not there is memory to change it.
            Err(Halt::Store(Error::Capacity)) => Ok(Here::Unsure),
            done => done,
        }
    }

    /// Count a message that was copied, and say what of it is not as it is
    /// there.
    fn copied(&self, message: &Message<'_>, is: Here) -> Result<(), Error> {
        let homes = self.homes.try_borrow().map_err(|_| Error::Busy)?;
        let present = self.present.try_borrow().map_err(|_| Error::Busy)?;
        let mut report = self.messages.try_borrow_mut().map_err(|_| Error::Busy)?;
        let place = message.folders().find_map(|id| present.home(&homes, id));
        let place = Place(place.map(|(_, name)| name));
        let id = message.id;
        let mut some = false;
        let mut say = |what: std::fmt::Arguments<'_>| {
            some = true;
            report.line(format_args!("message {id:?}{place} {what}"));
        };
        match is {
            Here::As | Here::Settled => {
                let has = |id: &str| match homes.get(id).map(|home| &home.is) {
                    // Of those that were deleted here one line says all.
                    Some(Is::At(_)) => true,
                    // Nobody asks any more where it is there.
                    Some(Is::Later) => is == Here::Settled,
                    Some(Is::None) | None => false,
                };
                for less in message.less(has) {
                    say(format_args!("is here without {less}"));
                }
                let is_here = |id: &&str| present.home(&homes, id).is_some();
                let folders = message.folders().filter(is_here);
                let (folders, flags) = (folders.count(), message.keywords().count());
                for (most, all, what) in [
                    (amend::FOLDERS, folders, "folders"),
                    (amend::FLAGS, flags, "flags"),
                ] {
                    if all > most {
                        say(format_args!("is here with {most} of its {all} {what}"));
                    }
                }
            }
            Here::Edited => say(format_args!(
                "is another way there, and was changed here since it was copied: it stays so"
            )),
            Here::Unsure => say(format_args!(
                "is here, and there was no memory to see to its folders and flags"
            )),
            // The report says how many.
            Here::Deleted => {}
        }
        let is_here = is != Here::Deleted;
        for home in message.folders().filter_map(|id| homes.get(id)) {
            home.held.set(home.held.get() + u64::from(is_here));
        }
        let count = self.count.get();
        self.count.set(Count {
            there: count.there + 1,
            here: count.here + u64::from(is_here),
            deleted: count.deleted + u64::from(!is_here),
            less: count.less + u64::from(some),
            ..count
        });
        Ok(())
    }

    /// Count a message that cannot be copied, and say why.
    fn failed(&self, id: &str, folders: Option<&Message<'_>>, why: Why) -> Result<(), Error> {
        let homes = self.homes.try_borrow().map_err(|_| Error::Busy)?;
        let present = self.present.try_borrow().map_err(|_| Error::Busy)?;
        let mut report = self.messages.try_borrow_mut().map_err(|_| Error::Busy)?;
        let place = folders.and_then(|one| one.folders().find_map(|id| present.home(&homes, id)));
        let place = Place(place.map(|(_, name)| name));
        report.line(format_args!("message {id:?}{place} is not copied: {why}"));
        let count = self.count.get();
        self.count.set(Count {
            there: count.there + 1,
            failed: count.failed + 1,
            ..count
        });
        Ok(())
    }

    /// Compare how many messages the other server says there are with those
    /// that have a receipt, each of which is asked for there by its id. So a
    /// message that no list showed is noticed, whatever the reason. Says
    /// whether there is none.
    fn compare(&self, source: &mut Source<impl Remote>, room: &mut Room<'_>) -> Result<bool, Halt> {
        use copying::Error as There;
        self.said.set(None);
        // What comes in from here on is not in this number, and is for the
        // next run.
        let total = |source: &mut Source<_>, _| source.total(room);
        let known = match insist(source, &mut Batch::one(), total) {
            Ok(Some(total)) => self
                .receipts(source, room, |_| Ok(true))
                .map(|said| Some((total, said))),
            Ok(None) => Ok(None),
            Err(error) => Err(error.into()),
        };
        let mut count = self.count.get();
        let why = match known {
            Ok(Some((total, said))) => {
                // Else one of its answers is wrong, or it changed meanwhile.
                let agrees = said.there.saturating_add(count.failed) == total;
                self.said.set(agrees.then_some(said));
                let known = said.there.min(total);
                count.here = known.saturating_sub(count.deleted);
                count.there = total.max(known + count.failed);
                let unseen = count.there - known - count.failed;
                count.unseen = Some(unseen);
                self.count.set(count);
                if self.copy.only_new {
                    return Ok(unseen == 0);
                }
                let unsaid = said.all.saturating_sub(said.there + said.gone);
                let mut report = self.messages.try_borrow_mut().map_err(|_| Error::Busy)?;
                if unsaid > 0 {
                    report.line(format_args!(
                        "the other server did not say of {unsaid} messages whether it still has \
                         them: they stay as they are here"
                    ));
                    self.less(1);
                }
                if !agrees && said.gone > 0 {
                    report.line(format_args!(
                        "{} messages seem to be deleted there, and stay here: the numbers that \
                         the other server gives do not agree",
                        said.gone
                    ));
                    self.less(1);
                }
                return Ok(unseen == 0);
            }
            Ok(None) | Err(Halt::There(There::Answer(_))) => {
                "the other server did not say how many messages there are, or which"
            }
            Err(Halt::There(There::Capacity) | Halt::Store(Error::Capacity)) => {
                "there was no memory to compare the messages here with those there"
            }
            Err(halt) => return Err(halt),
        };
        let mut report = self.messages.try_borrow_mut().map_err(|_| Error::Busy)?;
        report.line(format_args!(
            "{why}, so nobody knows whether its list showed all"
        ));
        Ok(true)
    }

    /// Add up what is there, and see whether what is not here yet has room.
    fn measure(&self, source: &mut Source<impl Remote>, room: &mut Room<'_>) -> Result<(), Halt> {
        let (mut all, mut bytes, mut need) = (Count::default(), 0u64, 0u64);
        self.list(source, room, |_, listed| {
            let page = match listed {
                Listed::Page(page) => page,
                Listed::Not(..) => {
                    all.there += 1;
                    &[]
                }
            };
            for (message, (noted, is_here)) in page.iter().zip(&self.known(page)?) {
                let size = message.size.unwrap_or(0).min(copying::MESSAGE) as u64;
                all.there += 1;
                bytes = bytes.saturating_add(size);
                match noted {
                    Some(_) if *is_here => all.here += 1,
                    Some(_) => all.deleted += 1,
                    None => need = need.saturating_add(ROWS + size + size / 4),
                }
            }
            self.moves.set((COUNTING, all, bytes));
            self.moving()
        })?;
        self.moves.set((COPYING, all, bytes));
        match self.copy.space.refuses(need) {
            None => Ok(()),
            Some(halt) => {
                self.count.set(all);
                self.bytes.set(bytes);
                Err(halt)
            }
        }
    }

    /// What was noted of each message of a page, and whether it is still
    /// here.
    fn known(&self, page: &[Message<'_>]) -> Result<BudgetVec<(Option<Noted>, bool)>, Halt> {
        let budget = self.copy.store.budget;
        let mut ids = BudgetVec::new(budget).map_err(|_| Error::Capacity)?;
        for message in page {
            ids.try_push(message.id).map_err(|_| Error::Capacity)?;
        }
        self.patiently(|| {
            self.read(|db, last| {
                let mut all = BudgetVec::new(budget).map_err(|_| CAPACITY)?;
                for noted in &self.noted(db, EMAIL, &ids)? {
                    all.try_push((*noted, false)).map_err(|_| CAPACITY)?;
                }
                for some in all.chunks_mut(256) {
                    let objects = some.iter().filter_map(|(noted, _)| noted.as_ref());
                    let objects = objects.map(|noted| &noted.object);
                    let mut found = BudgetVec::new(budget).map_err(|_| CAPACITY)?;
                    let asked = Ids::new(budget, 256, objects)?;
                    if asked.is_empty() {
                        continue;
                    }
                    asked.query(db, "emails_changed", self.copy.account, (1, 1), |row| {
                        sequence_within(row, 1, last)?;
                        found.try_push(id(row, 0)?).map_err(|_| CAPACITY)
                    })?;
                    for (noted, is_here) in some.iter_mut() {
                        *is_here = noted.is_some_and(|noted| found.contains(&noted.object));
                    }
                }
                Ok(all)
            })
        })
    }

    /// One pass over the folders and messages there.
    fn pass(&self, source: &mut Source<impl Remote>, room: &mut Room<'_>) -> Result<(), Halt> {
        self.look_again(source)?;
        self.list(source, room, |source, listed| {
            let page = match listed {
                Listed::Page(page) => page,
                Listed::Not(id, why) => {
                    let why = match why {
                        copying::Error::Answer("length") => Why::Listed,
                        copying::Error::Capacity => Why::Room,
                        why => Why::There(why),
                    };
                    return Ok(self.failed(id, None, why)?);
                }
            };
            let known = self.known(page)?;
            // A folder may be new there. What is not in the list then either
            // is none. This is looked at for a whole page at once, and before
            // any message is held.
            let mut is_new = false;
            for (message, (noted, is_here)) in page.iter().zip(&known) {
                is_new |= (noted.is_none() || *is_here) && self.is_new(message)?;
            }
            let looked = !is_new || self.look_again(source)?;
            for (message, (noted, is_here)) in page.iter().zip(&known) {
                let size = message.size.unwrap_or(0) as u64;
                self.bytes.set(self.bytes.get().saturating_add(size));
                // One that was cut off is still to get what it had there.
                let is_whole = |noted: &Noted| !copying::lacks_more(&noted.state);
                let is_old = self.copy.only_new && noted.as_ref().is_some_and(is_whole);
                let noted = match noted {
                    Some(_) if !is_here => {
                        self.copied(message, Here::Deleted)?;
                        self.moving()?;
                        continue;
                    }
                    Some(noted) => Ok(*noted),
                    None => self.message(source, message, looked)?,
                };
                match noted {
                    Ok(_) if is_old => self.copied(message, Here::Settled)?,
                    Ok(noted) => self.copied(message, self.follow(message, noted, looked)?)?,
                    Err(why) => self.failed(message.id, Some(message), why)?,
                }
                self.moving()?;
            }
            Ok(())
        })
    }

    /// Show all messages there to `see`.
    fn list<R: Remote>(
        &self,
        source: &mut Source<R>,
        room: &mut Room<'_>,
        mut see: impl FnMut(&mut Source<R>, Listed<'_>) -> Result<(), Halt>,
    ) -> Result<(), Halt> {
        use copying::Error as There;
        let (mut mark, mut batch) = (Mark::default(), source.batch());
        loop {
            let (page, next) = match source.page(mark, batch.limit(), room) {
                Ok(page) => page,
                Err(error) => {
                    if batch.again(source, error)? {
                        continue;
                    }
                    // It is about this one only if the server can still say
                    // that there is one.
                    match source.next(mark, room) {
                        Ok(Some(id)) => see(source, Listed::Not(id, error))?,
                        Ok(None) => return Ok(()),
                        Err(There::Away | There::Fails) => {
                            source.wait()?;
                            continue;
                        }
                        Err(error) => return Err(error.into()),
                    }
                    mark = mark.skip();
                    batch.done();
                    continue;
                }
            };
            let Some(next) = next else {
                return Ok(());
            };
            mark = next;
            batch.done();
            see(source, Listed::Page(&page))?;
        }
    }

    /// Copy a message that is not here, and give what is noted of it, or why
    /// it cannot be. `looked` says whether an id that is not in the last list
    /// is no folder.
    fn message(
        &self,
        source: &mut Source<impl Remote>,
        message: &Message<'_>,
        looked: bool,
    ) -> Result<Result<Noted, Why>, Halt> {
        use copying::Error as There;
        if self.is_early(message, looked)? {
            return Ok(Err(Why::Folder));
        }
        let bytes = match source.body(message, self.copy.store.budget) {
            Ok(bytes) => bytes,
            Err(There::Capacity) => return Ok(Err(Why::Room)),
            // It may have been deleted since it was listed. Then the next
            // pass does not show it.
            Err(why @ (There::Gone | There::Answer(_))) => return Ok(Err(Why::There(why))),
            Err(error) => return Err(error.into()),
        };
        let mut own = [0; MAX_ANCHOR_BYTES];
        let own = copying::message_id(&bytes, self.job(), &mut own);
        let content = Content::of(&bytes).map_err(Halt::from);
        let put = |content| self.patiently(|| self.put(message, content, own));
        match content.and_then(put) {
            Err(Halt::Store(Error::Capacity)) => Ok(Err(Why::Room)),
            done => done.map(Ok),
        }
    }

    /// Whether a message is in a folder that was not in the last list.
    fn is_new(&self, message: &Message<'_>) -> Result<bool, Error> {
        let homes = self.homes.try_borrow().map_err(|_| Error::Busy)?;
        let mut folders = message.folders();
        Ok(folders.any(|id| !homes.contains_key(id)))
    }

    /// Whether a message is in a folder that has no place here yet, but may
    /// have one in the next run.
    fn is_early(&self, message: &Message<'_>, looked: bool) -> Result<bool, Error> {
        let homes = self.homes.try_borrow().map_err(|_| Error::Busy)?;
        let mut folders = message.folders();
        Ok(folders.any(|id| match homes.get(id) {
            Some(home) => matches!(home.is, Is::Later),
            None => !looked,
        }))
    }

    /// Look at the folders. If there is no memory for that, what is known of
    /// them has to do, unless that is nothing, and the answer is false.
    fn look_again(&self, source: &mut Source<impl Remote>) -> Result<bool, Halt> {
        let done = self.folders(source);
        let homes = self.homes.try_borrow().map_err(|_| Error::Busy)?;
        match done {
            Err(Halt::Store(Error::Capacity)) if !homes.is_empty() => Ok(false),
            done => done.map(|()| true),
        }
    }

    /// Store a message, unless it is here by now, and give what is noted of it.
    fn put(
        &self,
        message: &Message<'_>,
        content: Content<'_>,
        own: Option<&str>,
    ) -> Result<Noted, Error> {
        let store = self.copy.store;
        let mut entropy = SystemEntropy::try_new()?;
        let job = self.job();
        let mut ids = [[0; 16]; 3];
        for id in &mut ids {
            entropy.fill(id)?;
        }
        let [email, blob, new] = ids;
        let mut db = store.connect(Role::Copy, job, &mut entropy)?;
        let mut sent = None;
        loop {
            let found = self.read_with(&mut db, |db, last| {
                if let Some(noted) = self.one(db, EMAIL, message.id)? {
                    return Ok(Found::Here(noted));
                }
                let thread = match message.thread {
                    Some(thread) => self.one(db, THREAD, thread)?,
                    None => None,
                };
                let thread = match thread {
                    Some(noted) if self.has_thread(db, &noted.object, last)? => Some(noted.object),
                    _ => None,
                };
                Ok(Found::Not {
                    last,
                    thread,
                    present: self.present(db)?,
                })
            })?;
            let (last, thread, present) = match found {
                Found::Here(noted) => return Ok(noted),
                Found::Not {
                    last,
                    thread,
                    present,
                } => (last, thread, present),
            };
            let mut objects = self.places(message, &present, TOGETHER + 1)?.ids;
            self.saw(present)?;
            // `follow` adds the others.
            let more = objects.len() > TOGETHER || message.keywords().nth(TOGETHER).is_some();
            objects.truncate(TOGETHER);
            let flags = message.keywords().take(TOGETHER);
            let state = copying::message_state(&objects, flags, more);
            let state = state.map_err(|_| Error::Capacity)?;
            if sent.is_none() {
                let content = (content.bytes, &content.digest);
                sent = Some(upload(&mut db, content, job, |_| Ok(()))?);
            }
            let mut calls = Calls::new(store.budget, sent.as_ref())?;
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
            if let Some(thread) = message.thread {
                note(&mut calls, THREAD, thread, thread_id, &[0; 32], None)?;
            }
            if self.publish(&mut db, last, &calls, job)? {
                let object = email;
                return Ok(Noted { object, state });
            }
        }
    }

    /// The folders that are here.
    fn present(&self, db: &mut Writer<'_, RoleSocket>) -> Result<Present, snapshot::Error> {
        let mut present = Present::new(self.copy.store.budget).map_err(|_| CAPACITY)?;
        folders(db, "mailbox_list", self.copy.account, |row| {
            let folder = id(row, 0)?;
            match row.get(3) {
                Some(Value::Text("inbox")) => present.inbox = Some(folder),
                Some(Value::Text("trash")) => present.trash = Some(folder),
                _ => {}
            }
            present.ids.try_push(folder).map_err(|_| CAPACITY)
        })?;
        Ok(present)
    }

    /// These are the folders here now, whatever was seen before.
    fn saw(&self, present: Present) -> Result<(), Error> {
        *self.present.try_borrow_mut().map_err(|_| Error::Busy)? = present;
        Ok(())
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
        self.clock()?;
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
        // The store shows the account only while the copy of it is open.
        let read = at_epoch(db, self.copy.epoch, |db| {
            let last = known_sequence(db, self.copy.account)?;
            last.map(|last| read(db, last)).transpose()
        })?;
        read.ok_or(Error::NotFound)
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

/// Ask about at most so many messages as `batch` says until the other server
/// answers. If it fails each time, that is its answer.
fn insist<R: Remote, V>(
    source: &mut Source<R>,
    batch: &mut Batch,
    mut ask: impl FnMut(&mut Source<R>, usize) -> Result<V, copying::Error>,
) -> Result<V, copying::Error> {
    use copying::Error as There;
    loop {
        let error = match ask(source, batch.limit()) {
            Ok(answer) => {
                batch.done();
                return Ok(answer);
            }
            Err(error) => error,
        };
        if !batch.again(source, error)? {
            return Err(match error {
                There::Fails => There::Answer("fails"),
                error => error,
            });
        }
    }
}

/// What of a message is here.
enum Found {
    Here(Noted),
    Not {
        last: u64,
        thread: Option<Id>,
        present: Present,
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
