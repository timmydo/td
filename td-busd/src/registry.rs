//! Who is on the bus, and how a message reaches them.
//!
//! Routing is what makes a broker a broker, and with one thread per connection
//! it is also where the design has to be careful: the thread that RECEIVES a
//! message is not the thread that owns the socket it is going to. Writing
//! straight to the recipient from the sender's thread would be simpler and is
//! wrong — a peer that never reads would block whoever sent to it, so any
//! application could stall any other by declining to drain its own socket.
//!
//! So every connection has an OUTBOX and a thread that drains it. A sender
//! appends and moves on; a recipient that will not read fills its own queue and
//! is disconnected for it. That is the shape applications/bus.md asks for when it says the queue
//! ceiling is in bytes: a queue is only a queue if somebody else owns the far
//! end of it.

use std::collections::VecDeque;
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::allocation::{self, Alloc};
use crate::lineage::{Caller, Identity, Named, Procfs};
use crate::match_rule::{Rule, MAX_RULES_PER_CONNECTION, MAX_RULE_TEXT_PER_CONNECTION};
use crate::transport::{MAX_CONNECTIONS, MAX_MESSAGE};
use crate::{message, policy};

/// The most bytes one connection may have waiting to be written.
///
/// **Reaching it refuses the SENDER; it does not disconnect the recipient.**
/// That is a change from what a draft of applications/bus.md specified, and review found why it
/// had to change: this ceiling is one whole maximum message, so two maximum
/// messages back to back exceed it BY CONSTRUCTION — the first is still in the
/// writer's hands when the second arrives, however promptly the recipient
/// reads. Under the old rule any peer could evict any other with two frames,
/// and `ListNames` hands every name to every caller, so one application could
/// walk the bus and evict every other application at no cost to itself. A
/// ceiling an attacker aims at someone else is not a bound — the same argument
/// the bus ceiling below is written from, applied to the case that is aimed at
/// someone else by definition.
///
/// The recipient's memory is still bounded, by this number. A peer that never
/// reads accumulates to it and then everyone writing to it is told
/// `LimitsExceeded`; it is removed when it becomes the BUS's largest consumer,
/// which is the right test for "this peer is the problem" because it compares
/// peers rather than trusting whoever happened to write last.
///
/// The ceiling is a whole message, and `push` accepts unconditionally into a
/// queue that is EMPTY AND HAS NOTHING IN FLIGHT, so a legal 16 MiB message is
/// not permanently undeliverable to a peer whose queue happened to be
/// non-empty. Without the ceiling the queue is the denial of service applications/bus.md
/// describes. The exception is per-connection only, and it is not an absolute
/// guarantee that a maximum message is always deliverable: the bus ceiling
/// below has no exception, so a maximum message is refused when the BUS is
/// near its bound. An earlier wording of this comment promised the guarantee
/// outright, which the code has never made true.
pub const MAX_OUTGOING_BYTES: usize = MAX_MESSAGE;

/// The same bound across the whole bus. applications/bus.md is explicit that this memory is
/// charged to `td-busd` rather than to any application's cgroup, so applications/resource-caps.md's
/// caps do not reach it and only this does.
pub const MAX_OUTGOING_BYTES_TOTAL: usize = MAX_MESSAGE * 4;

/// A secondary guard against many tiny messages, which the byte ceilings above
/// do not bound: a million one-byte frames cost far more in per-frame
/// bookkeeping than in bytes. applications/bus.md asks for the count to be exactly this — a
/// backstop beside the byte limit rather than the limit itself, which is the
/// mistake it records a draft having made.
pub const MAX_OUTGOING_MESSAGES: usize = 4096;

/// How many calls one connection may have outstanding at once, per applications/bus.md's
/// bounds list.
///
/// Charged to the CALLER. The table is the broker's memory and a peer that
/// could fill it without bound would be spending the broker's, but the peer
/// to charge is the one that chose to call: a callee cannot decline to be
/// called, so charging the callee would let one peer exhaust another's share
/// by calling it.
pub const MAX_PENDING_REPLIES: usize = 128;

/// Descriptors attached to frames held for one connection. The byte and frame
/// ceilings do not bound them: an otherwise tiny message can carry 64, so a
/// stalled recipient needs an explicit attachment ceiling as well.
pub const MAX_OUTGOING_FDS: usize = 64;

/// Descriptor attachments one admission key may hold queued across every
/// connection it has, and separately may hold as unclaimed freight: the
/// same as one connection's ceiling, so a key with many connections holds
/// what one holds, and a quarter of the bus's budget for each count,
/// so one key's two counts reach half the ceiling and cannot fill it. The
/// transport's `MAX_QUEUED_FDS_PER_INSTANCE` is this number, and a
/// compile-time assertion there pins the quarter.
pub const MAX_QUEUED_FDS_PER_KEY: usize = MAX_OUTGOING_FDS;

/// How long the bus's remedy waits for a relieved connection's writer to let
/// go of the frame it is holding. Short because `shutdown` is what releases
/// it: a `sendmsg` on a shut-down socket returns at once, so this is a bound
/// on a pathological writer rather than a wait anything normal reaches.
const SETTLE: Duration = Duration::from_millis(500);

/// A frame that did not fit, and why.
///
/// The frame comes BACK. applications/bus.md's remedy for the bus ceiling is to disconnect the
/// largest consumer and carry on, which means the caller wants to try again —
/// and retrying with a clone would double a 16 MiB message at the exact moment
/// the broker is short of memory.
#[derive(Debug)]
pub struct Rejected {
    pub why: Overflow,
    pub frame: QueuedFrame,
}

/// Why an append failed.
#[derive(Debug, PartialEq, Eq)]
pub enum Overflow {
    /// This connection is gone; nothing more will be written to it.
    Closed,
    /// A queue slot could not be reserved. This says nothing about quota.
    NoMemory,
    /// This recipient's own ceiling. Refuse delivery and leave it connected.
    /// Carry all counts to identify the cause. A draft reported
    /// every refusal as a byte overflow, so a flood of 4096 tiny frames was
    /// diagnosed as "bytes behind" with a byte count far under the ceiling.
    Connection {
        bytes: usize,
        frames: usize,
        fds: usize,
    },
    /// The recipient's admission key is at its share of the bus's descriptor
    /// budget across every connection it has, so this attachment is refused
    /// and the SENDER is told, as for one connection's own ceiling: a key's
    /// connections together may hold what one of them may, and nobody is
    /// disconnected for a recipient that is slow to read.
    Share(usize),
    /// The bus's ceiling. applications/bus.md calls this a broker-level condition: the fault is
    /// a policy elsewhere, so it is logged apart from an ordinary refusal.
    Bus(usize),
}

pub(crate) type DescriptorCounter = allocation::BudgetShared<AtomicUsize>;

#[derive(Debug)]
pub(crate) enum ChargeError {
    Full(usize),
    NoMemory,
}

/// One charge against one descriptor counter: the broker's open-descriptor
/// budget, or an admission key's share of it.
///
/// A BUS charge follows ownership from the receive-side freight queue into
/// one or more outgoing frames. Cloned broadcasts share the same descriptor
/// owner, so the broker counts the open file description once while each
/// recipient queue separately counts its attachment. A SHARE charge is the
/// holder's and does not follow the owner: the sender's key holds it while
/// the descriptors are unclaimed freight, and each recipient's key holds
/// its own once a frame carrying them is queued to it, because what a key's
/// share bounds is what that key's connections are keeping open.
#[derive(Debug)]
pub(crate) struct DescriptorCharge {
    counter: DescriptorCounter,
    count: usize,
}

impl DescriptorCharge {
    pub(crate) fn new(counter: DescriptorCounter, count: usize) -> Self {
        Self { counter, count }
    }

    /// Charge `count` against `counter` up to `ceiling`, or report what it
    /// holds. Compare-and-swap rather than fetch_add-then-check: an add that
    /// overshoots and backs off is briefly visible to another thread as a
    /// full counter, which refuses a peer that should have been taken.
    pub(crate) fn take(
        counter: &DescriptorCounter,
        count: usize,
        ceiling: usize,
    ) -> Result<Self, ChargeError> {
        let counter = counter.try_clone().map_err(|_| ChargeError::NoMemory)?;
        let mut held = counter.load(Ordering::Acquire);
        loop {
            let wanted = held.saturating_add(count);
            if wanted > ceiling {
                return Err(ChargeError::Full(held));
            }
            match counter.compare_exchange_weak(held, wanted, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Ok(Self::new(counter, count)),
                Err(seen) => held = seen,
            }
        }
    }

    pub(crate) fn count(&self) -> usize {
        self.count
    }

    /// Whether `other` was charged against this charge's counter.
    pub(crate) fn same_counter(&self, other: &Self) -> bool {
        DescriptorCounter::ptr_eq(&self.counter, &other.counter)
    }

    /// Merge `other` into this charge. The caller has checked
    /// `same_counter` first: a connection's bus and key are fixed at accept,
    /// so a mismatch is an ownership invariant broken rather than peer
    /// input, and the freight pair refuses it whole before either half is
    /// merged.
    pub(crate) fn merge(&mut self, mut other: Self) {
        self.count = self.count.saturating_add(other.count);
        other.count = 0;
    }

    pub(crate) fn split(&mut self, count: usize) -> Option<Self> {
        if count > self.count {
            return None;
        }
        let counter = self.counter.try_clone().ok()?;
        self.count = self.count.saturating_sub(count);
        Some(Self::new(counter, count))
    }
}

impl Drop for DescriptorCharge {
    fn drop(&mut self) {
        let _ = self
            .counter
            .try_update(Ordering::AcqRel, Ordering::Acquire, |held| {
                Some(held.saturating_sub(self.count))
            });
    }
}

#[derive(Debug)]
struct DescriptorOwner {
    // Close the descriptors before releasing their bus charge.
    fds: Vec<OwnedFd>,
    charge: DescriptorCharge,
}

/// One message's ordered descriptor array. Cloning shares ownership; it does
/// not call `dup`, and each `sendmsg` still installs a distinct array in its
/// recipient as SCM_RIGHTS requires.
#[derive(Debug)]
pub struct Descriptors {
    owner: allocation::BudgetShared<DescriptorOwner>,
}

#[derive(Debug)]
pub(crate) enum DescriptorError {
    InvalidCharge,
    NoMemory,
}

impl Descriptors {
    pub(crate) fn new(
        storage: &allocation::Budget,
        fds: Vec<OwnedFd>,
        charge: DescriptorCharge,
    ) -> Result<Self, DescriptorError> {
        let owner = DescriptorOwner { fds, charge };
        if owner.fds.len() != owner.charge.count() || owner.fds.len() > MAX_OUTGOING_FDS {
            return Err(DescriptorError::InvalidCharge);
        }
        let retained = owner
            .fds
            .capacity()
            .checked_mul(std::mem::size_of::<OwnedFd>())
            .ok_or(DescriptorError::NoMemory)?;
        allocation::BudgetShared::with_retained_bytes(storage, owner, retained)
            .map(|owner| Self { owner })
            .map_err(|_| DescriptorError::NoMemory)
    }

    pub fn try_clone(&self) -> Result<Self, allocation::BudgetError> {
        Ok(Self {
            owner: self.owner.try_clone()?,
        })
    }

    pub fn len(&self) -> usize {
        self.owner.fds.len()
    }

    pub fn raw<'a>(&'a self, numbers: &'a mut [RawFd; MAX_OUTGOING_FDS]) -> &'a [RawFd] {
        // new checked the length and the shared owner is immutable.
        let used = numbers.get_mut(..self.len()).unwrap_or_default();
        for (slot, fd) in used.iter_mut().zip(&self.owner.fds) {
            *slot = fd.as_raw_fd();
        }
        used
    }
}

/// Bytes and the descriptor array whose indices their body contains.
#[derive(Debug)]
pub struct QueuedFrame {
    pub bytes: Vec<u8>,
    pub descriptors: Option<Descriptors>,
    /// The recipient key's share charge for `descriptors`, taken as the frame
    /// joins a queue and given back when the frame is dropped: written,
    /// cleared by `close`, or refused. Kept on the frame so its lifetime is
    /// the attachment's and nothing has to remember to return it.
    share: Option<DescriptorCharge>,
}

impl QueuedFrame {
    pub fn plain(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            descriptors: None,
            share: None,
        }
    }

    pub fn carrying(bytes: Vec<u8>, descriptors: Descriptors) -> Self {
        Self {
            bytes,
            descriptors: Some(descriptors),
            share: None,
        }
    }

    fn fd_count(&self) -> usize {
        self.descriptors.as_ref().map(Descriptors::len).unwrap_or(0)
    }
}

struct Queue {
    admission: crate::allocation::Alloc,
    frames: VecDeque<QueuedFrame>,
    /// Bytes sitting in `frames`.
    bytes: usize,
    /// Bytes the writer has taken and not yet finished writing.
    ///
    /// This is the difference between bounding a QUEUE and bounding MEMORY,
    /// and a draft got it wrong in the way that matters: `take` uncharged the
    /// frame before handing it over, so a writer blocked in `sendmsg` against
    /// a peer that had stopped reading held a whole 16 MiB frame that no
    /// counter knew about — and the queue it came from was now empty, so the
    /// per-connection exception admitted another. That is the same multiplier
    /// the bus ceiling exists to prevent, rebuilt one frame lower down: eight
    /// blocked writers hold eight maximum messages whatever the counters say.
    /// The charge now lasts until the bytes are on the wire.
    in_flight: usize,
    /// Whether the writer is holding a frame, for the COUNT ceiling. A draft
    /// counted `frames.len()` alone, so taking one tiny frame off the deque
    /// let a peer hold one more than the backstop allows — the byte ceiling
    /// learned to count the writer's frame and the count ceiling did not.
    in_flight_frames: usize,
    /// Descriptor attachments in the deque and in the writer's hands. The
    /// underlying broker fd may be shared by broadcast clones, but each queue
    /// is bounded on what it will try to attach for its own recipient.
    fds: usize,
    in_flight_fds: usize,
    /// Refuses new frames. Set by `seal` and by `close`.
    accepting: bool,
    /// Nothing more will be written at all; `take` gives up rather than
    /// waiting. `seal` does NOT set this — that is the whole point of it.
    closed: bool,
}

impl Queue {
    // The writer cannot see the vacant slot while we hold the queue lock.
    // Keep the real frame with the sender until every charge has succeeded.
    fn reserve_frame(&mut self) -> Result<&mut QueuedFrame, Overflow> {
        crate::allocation::push_back(
            &self.admission,
            &mut self.frames,
            QueuedFrame::plain(Vec::new()),
        )
        .map_err(|_| Overflow::NoMemory)?;
        self.frames.back_mut().ok_or(Overflow::NoMemory)
    }

    /// Everything this connection is holding, queued or in flight.
    fn held(&self) -> usize {
        self.bytes.saturating_add(self.in_flight)
    }

    /// How many frames it is holding, on the same principle.
    fn frames_held(&self) -> usize {
        self.frames.len().saturating_add(self.in_flight_frames)
    }

    fn fds_held(&self) -> usize {
        self.fds.saturating_add(self.in_flight_fds)
    }
}

/// One connection's pending writes, and the socket they go to.
pub struct Outbox {
    /// The connection's socket, its one descriptor: read by the reader
    /// thread, written by the writer thread and shut down by whichever
    /// notices the connection is over.
    stream: UnixStream,
    queue: Mutex<Queue>,
    /// Woken when there is something to write, or nothing ever will be.
    ready: Condvar,
    /// Woken when a frame has finished being written. `flush_within` waits on
    /// this so a connection that is ending can put its last words on the wire
    /// before the socket goes down.
    written: Condvar,
    total: Arc<AtomicUsize>,
    /// The admission key's descriptor share this connection draws on when a
    /// frame with attachments is queued to it, shared with every other
    /// connection of the same key.
    share: DescriptorCounter,
    /// The serial the broker stamps on the next message it ORIGINATES to this
    /// connection.
    ///
    /// It lives here rather than on the connection because the sender it
    /// numbers for is `org.freedesktop.DBus`, which is one sender across the
    /// whole bus, while the stream those numbers have to stay distinct in is
    /// this one. A departing peer's sweep writes into a caller's outbox from
    /// the DEPARTING connection's thread, so a counter kept per connection
    /// would let two of them hand the same caller two messages from the same
    /// sender carrying the same serial.
    next_serial: AtomicU32,
    /// Whether this recipient completed `NEGOTIATE_UNIX_FD`. A sender may
    /// negotiate independently, so forwarding checks the destination too.
    unix_fd: AtomicBool,
}

/// A test's hold on an outbox's queue lock, as a barrier: `push_frame`
/// stops at the lock before it charges the recipient, so the sender's side
/// of the hand-off can be seen mid-dispatch.
#[cfg(test)]
pub(crate) struct QueueHold<'a> {
    _held: std::sync::MutexGuard<'a, Queue>,
}

impl Outbox {
    fn new(stream: UnixStream, total: Arc<AtomicUsize>, share: DescriptorCounter) -> Self {
        Self {
            stream,
            queue: Mutex::new(Queue {
                admission: crate::allocation::Alloc::UNLIMITED,
                frames: VecDeque::new(),
                bytes: 0,
                in_flight: 0,
                in_flight_frames: 0,
                fds: 0,
                in_flight_fds: 0,
                accepting: true,
                closed: false,
            }),
            ready: Condvar::new(),
            written: Condvar::new(),
            total,
            share,
            next_serial: AtomicU32::new(1),
            unix_fd: AtomicBool::new(false),
        }
    }

    pub fn set_unix_fd(&self, agreed: bool) {
        self.unix_fd.store(agreed, Ordering::Release);
    }

    pub fn accepts_unix_fd(&self) -> bool {
        self.unix_fd.load(Ordering::Acquire)
    }

    /// The next serial for a message the broker originates to this
    /// connection. Wraps to 1 rather than 0: zero is not a legal serial.
    pub fn take_serial(&self) -> u32 {
        let mut mine = self.next_serial.fetch_add(1, Ordering::Relaxed);
        if mine == 0 {
            mine = self.next_serial.fetch_add(1, Ordering::Relaxed);
        }
        mine
    }

    /// Append a frame for the writer thread. Never blocks on the recipient.
    #[cfg(test)]
    pub fn push(&self, frame: Vec<u8>) -> Result<(), Rejected> {
        self.push_frame(QueuedFrame::plain(frame))
    }

    /// Append bytes and their descriptor ownership for the writer thread.
    pub fn push_frame(&self, mut frame: QueuedFrame) -> Result<(), Rejected> {
        let mut queue = match self.queue.lock() {
            Ok(queue) => queue,
            // A poisoned queue belongs to a connection whose thread died
            // holding it. Treating that as closed is right and is also the
            // only option that does not panic on a broker's routing path.
            Err(_) => {
                return Err(Rejected {
                    why: Overflow::Closed,
                    frame,
                })
            }
        };
        if !queue.accepting {
            return Err(Rejected {
                why: Overflow::Closed,
                frame,
            });
        }
        let size = frame.bytes.len();
        let fds = frame.fd_count();
        // The empty-queue exception, so one legal message fits a connection
        // that is holding nothing. IN FLIGHT counts as holding: a frame the
        // writer is blocked on is this connection's memory just as much as one
        // still in the deque, and treating an emptied queue as empty while its
        // frame is still in the writer's hands is exactly the hole a draft
        // left here.
        if queue.held() > 0
            && (queue.held().saturating_add(size) > MAX_OUTGOING_BYTES
                || queue.frames_held() >= MAX_OUTGOING_MESSAGES
                || queue.fds_held().saturating_add(fds) > MAX_OUTGOING_FDS)
        {
            return Err(Rejected {
                why: Overflow::Connection {
                    bytes: queue.held(),
                    frames: queue.frames_held(),
                    fds: queue.fds_held(),
                },
                frame,
            });
        }
        let slot = match queue.reserve_frame() {
            Ok(slot) => slot,
            Err(why) => return Err(Rejected { why, frame }),
        };
        match self.charge_frame(size, fds) {
            Ok(share) => frame.share = share,
            Err(why) => {
                queue.frames.pop_back();
                return Err(Rejected { why, frame });
            }
        }
        *slot = frame;
        queue.bytes = queue.bytes.saturating_add(size);
        queue.fds = queue.fds.saturating_add(fds);
        drop(queue);
        self.ready.notify_one();
        Ok(())
    }

    fn charge_frame(&self, size: usize, fds: usize) -> Result<Option<DescriptorCharge>, Overflow> {
        // The recipient KEY's descriptor share, with no empty-queue exception
        // either: every connection of a key holds nothing at some moment, so
        // the exception applied here would multiply it by them. A key
        // at its share is refused the attachment as one connection at its own
        // ceiling is, and the SENDER is told; nothing is disconnected for it.
        let share = if fds == 0 {
            None
        } else {
            Some(
                DescriptorCharge::take(&self.share, fds, MAX_QUEUED_FDS_PER_KEY).map_err(
                    |error| match error {
                        ChargeError::Full(held) => Overflow::Share(held),
                        ChargeError::NoMemory => Overflow::NoMemory,
                    },
                )?,
            )
        };
        // The bus's budget, taken before the frame joins the queue so the two
        // counts cannot disagree. A refusal below drops `share` on the way
        // out, so a refused frame is charged to nobody.
        //
        // NO empty-queue exception here, and that asymmetry is the point. The
        // exception exists so one legal message is always deliverable to one
        // peer; applied to the bus as well it stops being an exception and
        // becomes a multiplier, since every connection's queue is empty at
        // some moment and 64 of them each landing a maximum message is 64
        // times the ceiling. Measured on the first draft: eight connections
        // took 134 MiB against a 67 MiB bound. When the BUS is full the right
        // answer is that the bus is full — applications/bus.md's remedy is to disconnect the
        // largest consumer, which the caller does with `relieve_largest`.
        let mut held = self.total.load(Ordering::Acquire);
        loop {
            let wanted = held.saturating_add(size);
            if wanted > MAX_OUTGOING_BYTES_TOTAL {
                return Err(Overflow::Bus(held));
            }
            match self.total.compare_exchange_weak(
                held,
                wanted,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(share),
                Err(seen) => held = seen,
            }
        }
    }

    /// How many bytes this connection is holding, queued or in flight. Used
    /// to pick the largest consumer when the bus's ceiling is reached — and it
    /// must count the in-flight frame, or the connection actually hoarding a
    /// whole message looks like the SMALLEST consumer and the remedy
    /// disconnects an innocent peer instead.
    pub fn pending(&self) -> usize {
        self.queue.lock().map(|queue| queue.held()).unwrap_or(0)
    }

    /// Frames in the deque and not yet taken by a writer, for a test that
    /// reads a queue nothing drains.
    #[cfg(test)]
    pub(crate) fn frames_pending(&self) -> usize {
        self.queue
            .lock()
            .map(|queue| queue.frames.len())
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn allow_growth(&self, attempts: usize) {
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .admission = crate::allocation::Alloc::new(attempts);
    }

    /// The queue's lock, for a test to hold as a barrier at the hand-off.
    #[cfg(test)]
    pub(crate) fn hold_queue(&self) -> QueueHold<'_> {
        QueueHold {
            _held: self
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        }
    }

    /// Descriptor attachments this connection is holding, queued or in the
    /// writer's hands. This is the descriptor-budget analogue of `pending`.
    pub fn pending_descriptors(&self) -> usize {
        self.queue.lock().map(|queue| queue.fds_held()).unwrap_or(0)
    }

    /// Stop accepting, wake the writer, and take the socket down so a reader
    /// blocked in `recvmsg` returns instead of waiting for a peer that will
    /// never be answered.
    pub fn close(&self) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.accepting = false;
            queue.closed = true;
            // What is dropped here was charged to the bus and must be handed
            // back, or a broker that has served enough connections believes it
            // is full of messages nobody is waiting for.
            //
            // The IN-FLIGHT bytes are NOT reclaimed here. The writer still has
            // that frame; the shutdown below is what will release it, and the
            // writer's own `finished` is the only thing that knows when the
            // memory is actually gone. A caller that needs the budget back
            // before it carries on wants `close_and_settle`.
            let dropped = queue.bytes;
            queue.frames.clear();
            queue.bytes = 0;
            queue.fds = 0;
            let _ = self
                .total
                .try_update(Ordering::AcqRel, Ordering::Acquire, |held| {
                    Some(held.saturating_sub(dropped))
                });
        }
        self.ready.notify_all();
        self.written.notify_all();
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    /// The next frame to write, waiting until there is one.
    ///
    /// The bytes move from `bytes` to `in_flight` rather than being given
    /// back: this connection still holds them, and the bus's count must say
    /// so until they are on the wire. The caller MUST call `finished` when the
    /// write completes, or this connection's budget never comes back.
    ///
    /// Returns `None` when nothing more will ever be written: the outbox is
    /// closed, or it is sealed and the queue has run dry.
    pub fn take(&self) -> Option<QueuedFrame> {
        let mut queue = self.queue.lock().ok()?;
        loop {
            if queue.closed {
                return None;
            }
            if let Some(frame) = queue.frames.pop_front() {
                let size = frame.bytes.len();
                let fds = frame.fd_count();
                queue.bytes = queue.bytes.saturating_sub(size);
                queue.in_flight = queue.in_flight.saturating_add(size);
                queue.in_flight_frames = queue.in_flight_frames.saturating_add(1);
                queue.fds = queue.fds.saturating_sub(fds);
                queue.in_flight_fds = queue.in_flight_fds.saturating_add(fds);
                return Some(frame);
            }
            if !queue.accepting {
                // Sealed and drained: the last words are out.
                return None;
            }
            queue = self.ready.wait(queue).ok()?;
        }
    }

    /// The frame `take` handed over is written AND DROPPED. Give its bytes
    /// back to the bus.
    ///
    /// The caller must have dropped the frame first. This is the whole
    /// difference between charging for a queue and charging for memory: a
    /// draft had `close` reclaim the in-flight bytes itself, which is earlier
    /// than the writer lets go — `close` only shuts the socket down, and the
    /// blocked `sendmsg` still has to return before the `Vec` is freed. The
    /// budget freed in that window is real budget against memory that is still
    /// live, so a caller retrying straight after a relief could admit a second
    /// maximum message beside the first. Nothing but the writer knows when the
    /// bytes are gone, so nothing but the writer gives them back.
    ///
    /// `min` guards the double-release anyway: a settle that gave up waiting
    /// may have written the frame off, and giving it back twice would drift
    /// the bus's count DOWN, which is the direction that silently removes the
    /// ceiling.
    pub fn finished(&self, size: usize, fds: usize) {
        if let Ok(mut queue) = self.queue.lock() {
            let give = size.min(queue.in_flight);
            queue.in_flight = queue.in_flight.saturating_sub(give);
            queue.in_flight_frames = queue.in_flight_frames.saturating_sub(1);
            queue.in_flight_fds = queue.in_flight_fds.saturating_sub(fds);
            let _ = self
                .total
                .try_update(Ordering::AcqRel, Ordering::Acquire, |held| {
                    Some(held.saturating_sub(give))
                });
        }
        self.written.notify_all();
    }

    /// Close, and wait for the writer to let go of the frame it is holding.
    ///
    /// `close` alone is not enough for a caller that is about to reuse the
    /// budget: it releases the socket, not the allocation. This waits for the
    /// writer's `finished`, which is bounded because `shutdown` is what
    /// unblocks the writer and a `sendmsg` on a shut-down socket returns at
    /// once. On timeout the bytes stay CHARGED rather than being written off:
    /// a writer that is not making progress really is still holding them, and
    /// over-counting tightens the ceiling where under-counting removes it.
    pub fn close_and_settle(&self, patience: Duration) {
        self.close();
        // `Instant + Duration` PANICS on overflow, and this crate does not
        // panic. A patience that cannot be added to now is treated as no
        // patience at all, which is the safe direction: the caller closes
        // either way.
        let Some(deadline) = Instant::now().checked_add(patience) else {
            return;
        };
        let Ok(mut queue) = self.queue.lock() else {
            return;
        };
        while queue.in_flight > 0 {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return;
            };
            let Ok((held, timeout)) = self.written.wait_timeout(queue, left) else {
                return;
            };
            if timeout.timed_out() {
                return;
            }
            queue = held;
        }
    }

    /// A reply whose pending record was consumed could not be queued.
    /// Wake the reader so serve can flush earlier frames before closing.
    pub fn end_wait(&self) {
        self.seal();
        let _ = self.stream.shutdown(Shutdown::Read);
    }

    /// Stop accepting new frames, but keep and write what is already queued.
    ///
    /// This is what makes a diagnosis survive the connection it explains. A
    /// draft called `close` on every exit path from `serve`, which cleared the
    /// queue and shut the socket down — so a peer that made a bad call and
    /// then a fatal one got a bare EOF instead of the error reply the broker
    /// had already written for it, depending only on whether the writer thread
    /// happened to be scheduled in between.
    pub fn seal(&self) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.accepting = false;
        }
        self.ready.notify_all();
    }

    /// Wait, to a deadline, until everything queued has been written.
    ///
    /// Bounded because the peer may be alive and simply not reading, in which
    /// case the writer is blocked in `sendmsg` and would never finish. The
    /// caller closes afterwards either way; this only buys the frames that
    /// CAN go out the chance to.
    pub fn flush_within(&self, patience: Duration) {
        // `Instant + Duration` PANICS on overflow, and this crate does not
        // panic. A patience that cannot be added to now is treated as no
        // patience at all, which is the safe direction: the caller closes
        // either way.
        let Some(deadline) = Instant::now().checked_add(patience) else {
            return;
        };
        let Ok(mut queue) = self.queue.lock() else {
            return;
        };
        while queue.held() > 0 && !queue.closed {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return;
            };
            let Ok((held, timeout)) = self.written.wait_timeout(queue, left) else {
                return;
            };
            if timeout.timed_out() {
                return;
            }
            queue = held;
        }
    }

    /// Bytes sitting in the deque, not counting the one the writer holds.
    #[cfg(test)]
    fn queued(&self) -> usize {
        self.queue.lock().map(|queue| queue.bytes).unwrap_or(0)
    }

    /// Bytes the writer has taken and not yet finished writing.
    #[cfg(test)]
    fn in_flight(&self) -> usize {
        self.queue.lock().map(|queue| queue.in_flight).unwrap_or(0)
    }

    /// `push`, reduced to why it failed. Tests care about the reason; the
    /// frame that comes back with it is for the retry the broker does.
    #[cfg(test)]
    fn offer(&self, frame: Vec<u8>) -> Result<(), Overflow> {
        self.push(frame).map_err(|rejected| rejected.why)
    }

    /// The socket this outbox writes to.
    ///
    /// The caller writes; this type does not. `sendmsg` lives behind the one
    /// raw-syscall surface UNSAFE.md, td-busd rosters, and the transport is its
    /// only caller, so the queue hands the socket over rather than reaching
    /// for the syscall itself. The split also puts descriptor attachment where
    /// descriptors already are.
    pub fn stream(&self) -> &UnixStream {
        &self.stream
    }
}

pub type SharedOutbox = allocation::BudgetShared<Outbox>;

/// One connection as the bus knows it.
struct Registered {
    unique: String,
    outbox: SharedOutbox,
    /// What the kernel said about the peer behind this name, taken once at
    /// accept. Two plain numbers rather than the syscall layer's type: the
    /// directory answers questions about a name, and it should not have to
    /// name the raw-syscall module to do it.
    uid: u32,
    pid: i32,
    /// The confinement decision made once at accept. Name queries and match
    /// delivery both derive their answers from this one stored decision.
    identity: Identity,
    matches: Vec<RuleEntry>,
    match_bytes: usize,
}

struct RuleEntry {
    rule: Rule,
    bytes: usize,
}

/// Why an installed match rule could not be changed.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum MatchChange {
    NoMemory,
    NoSuchPeer,
    TooMany,
    TooMuchText,
    NotFound,
}

/// One recipient selected for a broadcast. There is at most one entry per
/// connection even when several of its rules match.
pub struct Subscriber {
    unique: PeerName,
    pub outbox: SharedOutbox,
}

impl Subscriber {
    pub fn unique(&self) -> &str {
        self.unique.as_str().unwrap_or("<invalid peer>")
    }
}

// The broker assigns every peer's unique name in Bus::reserve:
// ":1." and at most ten decimal digits of a u32.
const UNIQUE_NAME_BYTES: usize = 3 + 10;

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct PeerName {
    bytes: [u8; UNIQUE_NAME_BYTES],
    len: u8,
}

impl PeerName {
    fn copy(name: &str) -> Option<Self> {
        let mut bytes = [0; UNIQUE_NAME_BYTES];
        bytes
            .get_mut(..name.len())?
            .copy_from_slice(name.as_bytes());
        Some(Self {
            bytes,
            len: u8::try_from(name.len()).ok()?,
        })
    }

    pub fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(self.bytes.get(..usize::from(self.len))?).ok()
    }

    fn matches(&self, name: &str) -> bool {
        usize::from(self.len) == name.len() && self.bytes.get(..name.len()) == Some(name.as_bytes())
    }
}

/// One directory snapshot, with one span per name in wire order.
/// The text stays packed while the unique-name spans are sorted.
#[derive(Default)]
pub struct NameSnapshot {
    spans: Vec<(usize, usize)>,
    text: String,
}

impl NameSnapshot {
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.spans
            .iter()
            .filter_map(|&(start, end)| self.text.get(start..end))
    }
}

pub struct Credentials {
    pub uid: u32,
    pub pid: i32,
    pub app_id: Option<String>,
}

/// One call that has been routed and not yet answered.
///
/// applications/bus.md asks for this table for two reasons and the second is the sharper one.
/// A caller whose callee disconnects mid-call otherwise waits for ever, which
/// is the "left waiting on a serial" failure applications/bus.md argues against everywhere
/// else. And with nothing recording which call is outstanding to whom, ANY
/// peer may send a `METHOD_RETURN` carrying an arbitrary `REPLY_SERIAL` to
/// any other peer — libdbus and GDBus both match a pending call by serial
/// without checking who answered — so one peer can answer a call another made
/// to a third, and the client library hands it to the caller as the answer.
/// The broker stamps a truthful SENDER, which makes that detectable; this is
/// what detects it.
struct Pending {
    /// Who is waiting, and the serial it is waiting on. The pair is the
    /// identity of the call: serials are unique per connection, not globally.
    caller: PeerName,
    serial: u32,
    /// Who was asked, and therefore the only connection whose answer counts.
    callee: PeerName,
}

/// The most well-known names one connection may hold or queue for.
///
/// A bound rather than a policy: applications/bus.md's default sandboxed policy owns no name
/// at all, so this is what stops an UNCONFINED peer -- which this design
/// deliberately leaves unrestricted otherwise -- from filling the directory
/// with names nobody will ever ask for. Thirty-two is `MAX_SERVICES`, and for
/// the same reason: an instance that predeclares more names than that is
/// describing something other than an application.
pub const MAX_NAMES_PER_CONNECTION: usize = 32;

/// The most connections that may want one name at once, owner included.
///
/// The queue is the part of `RequestName` that holds memory on behalf of
/// peers that are not using it, so it is the part that needs a number. A
/// caller refused for want of room is told `EXISTS`, which is the same answer
/// it would get for asking without `DO_NOT_QUEUE`'s alternative -- the name
/// is taken and this caller does not have it.
pub const MAX_NAME_QUEUE: usize = 16;

/// `RequestName` flags, as the specification numbers them.
pub const NAME_FLAG_ALLOW_REPLACEMENT: u32 = 0x1;
pub const NAME_FLAG_REPLACE_EXISTING: u32 = 0x2;
pub const NAME_FLAG_DO_NOT_QUEUE: u32 = 0x4;

/// What `request_name` did, in the specification's numbering.
#[derive(Debug, PartialEq, Eq)]
pub enum Requested {
    /// The caller holds the name now.
    PrimaryOwner,
    /// Somebody else holds it and the caller is waiting behind them.
    InQueue,
    /// Somebody else holds it and the caller declined to wait -- or there was
    /// no room left to wait in.
    Exists,
    /// The caller already held it; its flags were updated.
    AlreadyOwner,
}

/// The reserved-namespace check and the ownership change are one directory
/// operation, so replacing an activation record cannot race a name claim.
pub enum PortalRequested {
    /// Storage for the claim or its ownership announcement was refused.
    NoMemory,
    /// This exact live process was not activated for this exact name.
    Unauthorized,
    /// The directory lock was poisoned while deciding the request.
    Unavailable,
    /// The grant matched and `RequestName` was applied normally.
    Requested(Requested, Option<Handover>),
}

/// What the second half of supervised portal activation established.
pub(crate) enum PortalActivation {
    /// The predecessor and pending grant are both still in place.
    NoMemory,
    /// The token, caller, ancestry, or live supervisor did not prove out.
    Unauthorized,
    /// The directory lock was poisoned while deciding the activation.
    Unavailable,
    /// The grant replaced its predecessor and caused these ownership changes.
    Activated(Vec<Handover>),
}

impl Requested {
    pub fn code(&self) -> u32 {
        match self {
            Self::PrimaryOwner => 1,
            Self::InQueue => 2,
            Self::Exists => 3,
            Self::AlreadyOwner => 4,
        }
    }
}

/// What `release_name` did, in the specification's numbering.
#[derive(Debug, PartialEq, Eq)]
pub enum Released {
    /// The caller held it or was queued for it, and no longer is.
    Done,
    /// Nobody holds that name.
    NonExistent,
    /// Somebody holds it and it is not this caller.
    NotOwner,
}

impl Released {
    pub fn code(&self) -> u32 {
        match self {
            Self::Done => 1,
            Self::NonExistent => 2,
            Self::NotOwner => 3,
        }
    }
}

/// A name changing hands, for the connections that have to be told.
///
/// `NameAcquired` and `NameLost` are DIRECTED signals: each goes to the one
/// connection it is about, so they need no subscription and land with the
/// machinery this broker already has. `NameOwnerChanged` is the subscribed,
/// per-recipient-filtered broadcast form of the same transition.
pub struct Handover {
    pub name: String,
    /// The connection that no longer holds it, if there was one.
    lost: Option<PeerName>,
    /// The connection that holds it now, if anybody does.
    gained: Option<PeerName>,
}

impl Handover {
    fn prepare(
        storage: &Alloc,
        name: &str,
        lost: Option<PeerName>,
        gained: Option<PeerName>,
    ) -> Result<Self, allocation::Error> {
        Ok(Self {
            name: allocation::string_in(storage, name)?,
            lost,
            gained,
        })
    }

    pub fn lost(&self) -> Option<&str> {
        self.lost.as_ref().and_then(PeerName::as_str)
    }

    pub fn gained(&self) -> Option<&str> {
        self.gained.as_ref().and_then(PeerName::as_str)
    }
}

/// One connection's claim on a well-known name.
struct Claim {
    unique: PeerName,
    /// Present only for a reserved portal claim. Promotion is allowed only
    /// while this exact process is the active grant holder.
    portal: Option<Caller>,
    /// Whether this holder consents to being replaced by a later caller that
    /// asks with `REPLACE_EXISTING`.
    allow_replacement: bool,
    /// Whether being displaced means leaving rather than going back in the
    /// queue.
    do_not_queue: bool,
}

/// A well-known name and everyone who wants it, the holder first.
struct Owned {
    name: String,
    queue: Vec<Claim>,
}

/// What resolving a destination and recording a call to it found.
pub enum Routing {
    /// Nothing on this bus answers to that name.
    Absent,
    /// No storage for this call. Nothing was recorded or forwarded.
    NoMemory,
    /// The caller already holds `MAX_PENDING_REPLIES` unanswered calls.
    TooMany,
    /// The caller already has a call outstanding on that serial.
    Repeated,
    /// The callee's outbox, with the call recorded against the connection
    /// this lookup actually resolved.
    Ready(SharedOutbox),
}

/// What a departing connection left behind.
pub struct Departure {
    /// Announce the departing peer's unique name by reference.
    pub unique_lost: bool,
    /// Calls routed to it that will now never be answered.
    pub abandoned: Vec<Abandoned>,
    /// Well-known names it was holding, and whoever has them now.
    pub handovers: Vec<Handover>,
}

/// A call left unanswered because the peer it was routed to has gone.
pub struct Abandoned {
    pub outbox: SharedOutbox,
    caller: PeerName,
    pub serial: u32,
}

impl Abandoned {
    pub fn caller(&self) -> Option<&str> {
        self.caller.as_str()
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum RegistrationError {
    NoMemory,
    Exhausted,
    Unavailable,
}

impl From<allocation::Error> for RegistrationError {
    fn from(_: allocation::Error) -> Self {
        Self::NoMemory
    }
}

impl std::fmt::Display for RegistrationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoMemory => "no memory for peer registration",
            Self::Exhausted => "the bus has run out of unique names",
            Self::Unavailable => "the bus directory is unavailable",
        })
    }
}

/// A slot held across encoding and queuing Hello, without the directory lock.
pub struct PendingPeer<'a> {
    directory: &'a Mutex<Directory>,
    peer: Option<Registered>,
}

impl PendingPeer<'_> {
    pub fn publish(mut self) -> Result<(), RegistrationError> {
        let mut directory = self
            .directory
            .lock()
            .map_err(|_| RegistrationError::Unavailable)?;
        let peer = self.peer.take().ok_or(RegistrationError::Unavailable)?;
        directory.reserved = directory.reserved.saturating_sub(1);
        // Even concurrent Hellos have room. Publication must not allocate.
        allocation::push_in(&Alloc::new(0), &mut directory.peers, peer)?;
        Ok(())
    }
}

impl Drop for PendingPeer<'_> {
    fn drop(&mut self) {
        if self.peer.is_some() {
            if let Ok(mut directory) = self.directory.lock() {
                directory.reserved = directory.reserved.saturating_sub(1);
            }
        }
    }
}

struct Directory {
    /// The N in `:1.N`. Monotonic and never reused: a unique name that came
    /// back would let a message written for one connection reach its
    /// successor, which is the one thing a unique name exists to prevent.
    next: u32,
    /// Pending Hello replies with their own vacant slots in peers.
    reserved: usize,
    peers: Vec<Registered>,
    storage: Alloc,
    /// Under the SAME lock as `peers`, deliberately. A departing connection
    /// has to leave the directory and sweep its outstanding calls as one act:
    /// with two locks a caller could be handed a `NoReply` for a callee that
    /// a concurrent `route` had just found still present, or the reverse.
    pending: Vec<Pending>,
    /// Well-known names and their queues, under the same lock for the same
    /// reason: a departing connection gives up its names, hands them to
    /// whoever was waiting, and stops routing, and a lookup that saw two of
    /// those three would route to a peer that had already gone.
    owned: Vec<Owned>,
    /// The exact supervised process allowed to claim the listed reserved
    /// portal services. The reservation itself is compiled in and survives
    /// this process disappearing; a replacement receives a new root-issued
    /// activation record rather than racing an ordinary peer for the name.
    portal: Option<PortalGrant>,
    /// One root supervisor waiting for its child to prove the other half of
    /// activation. A single slot bounds both the token and held pidfd.
    portal_pending: Option<PortalPreparation>,
}

struct PortalGrant {
    process: Caller,
    names: Vec<String>,
}

struct PortalPreparation {
    supervisor: Caller,
    supervisor_pidfd: OwnedFd,
    names: Vec<String>,
    token: [u8; crate::auth::GUID_LEN],
}

/// The bus's directory.
pub struct Bus {
    directory: Mutex<Directory>,
    total_outgoing: Arc<AtomicUsize>,
    /// Held across an ownership change AND the signals that announce it.
    ///
    /// Separate from the directory lock because the announcements need the
    /// directory to find the outboxes they go to. What it buys is ORDER: the
    /// directed `NameAcquired`/`NameLost` pair is a state machine, so two
    /// transitions whose signals interleave tell a peer a false story. B
    /// replaces A and C replaces B; if C's `NameLost` for B is queued before
    /// B's own `NameAcquired`, B is told it lost the name and then that it
    /// holds it, while C is the holder and nothing said so.
    ordering: Mutex<()>,
}

impl Default for Bus {
    fn default() -> Self {
        Self::new()
    }
}

impl Bus {
    pub fn new() -> Self {
        Self {
            directory: Mutex::new(Directory {
                next: 1,
                reserved: 0,
                peers: Vec::new(),
                storage: Alloc::UNLIMITED,
                pending: Vec::new(),
                owned: Vec::new(),
                portal: None,
                portal_pending: None,
            }),
            total_outgoing: Arc::new(AtomicUsize::new(0)),
            ordering: Mutex::new(()),
        }
    }

    /// Take the ownership-transition order, for as long as the guard lives.
    ///
    /// `None` if it is poisoned, which means a thread died mid-transition. The
    /// caller goes on without it: an unordered announcement is worse than an
    /// ordered one and better than none, and a broker that stopped handing out
    /// names because one connection panicked would be a worse failure than the
    /// one it is guarding against.
    pub fn ordering(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
        self.ordering.lock().ok()
    }

    /// First half of portal activation: retain one proved root supervisor,
    /// its pidfd, and an unguessable token its intended child must return.
    pub(crate) fn prepare_portal(
        &self,
        supervisor: Caller,
        supervisor_pidfd: OwnedFd,
        names: Vec<String>,
        token: &str,
    ) -> Result<(), &'static str> {
        Self::validate_portal_names(&names)?;
        const BAD_TOKEN: &str = "a portal token must be 32 lowercase hex digits";
        let token = crate::auth::Guid::new(token)
            .map_err(|_| BAD_TOKEN)?
            .as_str()
            .as_bytes()
            .try_into()
            .map_err(|_| BAD_TOKEN)?;
        let mut directory = self
            .directory
            .lock()
            .map_err(|_| "the bus directory is poisoned")?;
        directory.portal_pending = Some(PortalPreparation {
            supervisor,
            supervisor_pidfd,
            names,
            token,
        });
        Ok(())
    }

    /// Second half: the token-bearing child is proved by its own connection,
    /// while the retained pidfd proves the preparing supervisor is still the
    /// same process. Superseded owned and queued claims are revoked under this
    /// same lock.
    pub(crate) fn complete_portal(
        &self,
        procfs: &dyn Procfs,
        token: &str,
        process: Caller,
        parent: i32,
    ) -> PortalActivation {
        let Ok(mut directory) = self.directory.lock() else {
            return PortalActivation::Unavailable;
        };
        let Directory {
            storage,
            owned,
            portal_pending,
            ..
        } = &mut *directory;
        let Some(pending) = portal_pending.as_mut() else {
            return PortalActivation::Unauthorized;
        };
        let supervisor_live = procfs.named_by(pending.supervisor_pidfd.as_raw_fd())
            == Named::Pid(pending.supervisor.pid);
        let authorized = token.as_bytes() == pending.token
            && supervisor_live
            && parent == pending.supervisor.pid
            && process.starttime >= pending.supervisor.starttime;
        if !authorized {
            return PortalActivation::Unauthorized;
        }
        let Ok(handovers) = Self::revoke_portal_claims(storage, owned, process, &pending.names)
        else {
            return PortalActivation::NoMemory;
        };
        let names = std::mem::take(&mut pending.names);
        directory.portal_pending = None;
        directory.portal = Some(PortalGrant { process, names });
        PortalActivation::Activated(handovers)
    }

    pub(crate) fn validate_portal_names(names: &[impl AsRef<str>]) -> Result<(), &'static str> {
        // At most 32 entries. Comparing against the prefix needs no auxiliary set.
        if names.is_empty()
            || names.len() > MAX_NAMES_PER_CONNECTION
            || names.iter().enumerate().any(|(i, name)| {
                let name = name.as_ref();
                !crate::name::valid_well_known_name(name)
                    || !policy::is_portal_service_name(name)
                    || names.iter().take(i).any(|prior| prior.as_ref() == name)
            })
        {
            return Err(
                "portal activation requires a bounded list of distinct exact portal service names",
            );
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn activate_portal_for_test(
        &self,
        process: Caller,
        names: Vec<String>,
    ) -> Result<Vec<Handover>, String> {
        Self::validate_portal_names(&names)?;
        let mut directory = self
            .directory
            .lock()
            .map_err(|_| "the bus directory is poisoned".to_string())?;
        let Directory { storage, owned, .. } = &mut *directory;
        let handovers = Self::revoke_portal_claims(storage, owned, process, &names)
            .map_err(|_| "portal ownership storage")?;
        directory.portal = Some(PortalGrant { process, names });
        Ok(handovers)
    }

    /// Make an outbox for a connection, before it has a name. A connection has
    /// a socket and a queue from the moment it is accepted; what `Hello` adds
    /// is the NAME, and until then nothing can address it.
    pub fn try_outbox_for(
        &self,
        owners: &allocation::Budget,
        stream: UnixStream,
        share: DescriptorCounter,
    ) -> Result<SharedOutbox, allocation::BudgetError> {
        SharedOutbox::new(
            owners,
            Outbox::new(stream, Arc::clone(&self.total_outgoing), share),
        )
    }

    /// Take the next unique name WITHOUT becoming routable under it.
    ///
    /// Split from `publish` because the order matters: a draft registered the
    /// outbox and then built the `Hello` reply, which leaves a window in which
    /// the connection is addressable and has not yet been told its own name.
    /// Names are sequential and `ListNames` discloses the highest, so a peer
    /// can aim at the next one and land a method call ahead of the reply — and
    /// the first frame a client library reads is then a stranger's call rather
    /// than the answer to the only message it has sent.
    pub fn reserve(
        &self,
        admission: &Alloc,
        outbox: &SharedOutbox,
        uid: u32,
        pid: i32,
        identity: &Identity,
    ) -> Result<(String, PendingPeer<'_>), RegistrationError> {
        let identity = identity.copy_in(admission)?;
        let mut directory = self
            .directory
            .lock()
            .map_err(|_| RegistrationError::Unavailable)?;
        let next = directory
            .next
            .checked_add(1)
            .ok_or(RegistrationError::Exhausted)?;
        let mut storage = [0; UNIQUE_NAME_BYTES];
        let name = allocation::format_into(&mut storage, format_args!(":1.{}", directory.next))
            .map_err(|_| RegistrationError::Exhausted)?;
        let unique = allocation::string_in(admission, name)?;
        let peer = Registered {
            unique: allocation::string_in(admission, name)?,
            outbox: outbox
                .try_clone()
                .map_err(|_| RegistrationError::NoMemory)?,
            uid,
            pid,
            identity,
            matches: Vec::new(),
            match_bytes: 0,
        };
        let reserved = directory
            .reserved
            .checked_add(1)
            .ok_or(RegistrationError::NoMemory)?;
        allocation::reserve_vec(admission, &mut directory.peers, reserved)?;
        directory.reserved = reserved;
        directory.next = next;
        Ok((
            unique,
            PendingPeer {
                directory: &self.directory,
                peer: Some(peer),
            },
        ))
    }

    /// `reserve` and `publish` together, for callers with nothing to say in
    /// between. Tests use this; `say_hello` deliberately does not.
    #[cfg(test)]
    pub(crate) fn join(
        &self,
        outbox: &SharedOutbox,
        uid: u32,
        pid: i32,
    ) -> Result<String, RegistrationError> {
        let admission = Alloc::UNLIMITED;
        let (unique, pending) =
            self.reserve(&admission, outbox, uid, pid, &Identity::Unconfined)?;
        pending.publish()?;
        Ok(unique)
    }

    /// Install one parsed match rule, charging both the rule and its original
    /// text to the connection that asked for it.
    pub fn add_match(
        &self,
        unique: &str,
        text_bytes: usize,
        rule: Rule,
    ) -> Result<(), MatchChange> {
        let mut directory = self.directory.lock().map_err(|_| MatchChange::NoSuchPeer)?;
        let Directory { peers, storage, .. } = &mut *directory;
        let peer = peers
            .iter_mut()
            .find(|peer| peer.unique == unique)
            .ok_or(MatchChange::NoSuchPeer)?;
        if peer.matches.len() >= MAX_RULES_PER_CONNECTION {
            return Err(MatchChange::TooMany);
        }
        if peer.match_bytes.saturating_add(text_bytes) > MAX_RULE_TEXT_PER_CONNECTION {
            return Err(MatchChange::TooMuchText);
        }
        allocation::push_in(
            storage,
            &mut peer.matches,
            RuleEntry {
                rule,
                bytes: text_bytes,
            },
        )
        .map_err(|_| MatchChange::NoMemory)?;
        peer.match_bytes = peer.match_bytes.saturating_add(text_bytes);
        Ok(())
    }

    /// Remove the first semantically equal rule, as the D-Bus method
    /// specifies. Whitespace, quoting and term order therefore need not be the
    /// same spelling used at `AddMatch`.
    pub fn remove_match(&self, unique: &str, rule: &Rule) -> Result<(), MatchChange> {
        let mut directory = self.directory.lock().map_err(|_| MatchChange::NoSuchPeer)?;
        let peer = directory
            .peers
            .iter_mut()
            .find(|peer| peer.unique == unique)
            .ok_or(MatchChange::NoSuchPeer)?;
        let at = peer
            .matches
            .iter()
            .position(|entry| &entry.rule == rule)
            .ok_or(MatchChange::NotFound)?;
        let removed = peer.matches.remove(at);
        peer.match_bytes = peer.match_bytes.saturating_sub(removed.bytes);
        Ok(())
    }

    /// Select one copy of a broadcast for every connection with at least one
    /// matching rule and permission to see its source.
    ///
    /// `subject` is the name carried by `NameOwnerChanged`. That signal is
    /// broker-originated, but its visibility is the visibility of the name it
    /// describes rather than the universally-visible broker name.
    pub fn subscribers(
        &self,
        storage: &Alloc,
        broadcast: &message::Message<'_>,
        sender: &str,
        subject: Option<&str>,
    ) -> Result<Vec<Subscriber>, allocation::Error> {
        if broadcast.kind != message::MessageType::Signal || broadcast.fields.destination.is_some()
        {
            return Ok(Vec::new());
        }
        let Ok(directory) = self.directory.lock() else {
            return Ok(Vec::new());
        };
        // A connection can hold or queue for at most this many names.
        // Borrow them only while the directory stays locked.
        let mut aliases;
        let source_names = if subject.is_some() || directory.owned.is_empty() {
            &[][..]
        } else {
            aliases = [""; MAX_NAMES_PER_CONNECTION];
            let mut count = 0;
            for owned in &directory.owned {
                if owned
                    .queue
                    .first()
                    .is_some_and(|claim| claim.unique.matches(sender))
                {
                    *aliases.get_mut(count).ok_or(allocation::Error)? = owned.name.as_str();
                    count += 1;
                }
            }
            aliases.get(..count).ok_or(allocation::Error)?
        };
        let mut selected = Vec::new();
        for peer in &directory.peers {
            let visible = if let Some(name) = subject {
                policy::may_see(&peer.identity, Some(&peer.unique), name)
            } else {
                policy::may_see(&peer.identity, Some(&peer.unique), sender)
                    || source_names
                        .iter()
                        .any(|name| policy::may_see(&peer.identity, Some(&peer.unique), name))
            };
            if !visible {
                continue;
            }
            let matched = peer.matches.iter().any(|entry| {
                entry.rule.matches(broadcast, sender, |wanted| {
                    policy::may_see(&peer.identity, Some(&peer.unique), wanted)
                        && source_names.contains(&wanted)
                })
            });
            if matched {
                let subscriber = Subscriber {
                    unique: PeerName::copy(&peer.unique).ok_or(allocation::Error)?,
                    outbox: peer.outbox.try_clone().map_err(|_| allocation::Error)?,
                };
                allocation::push_in(storage, &mut selected, subscriber)?;
            }
        }
        Ok(selected)
    }

    /// Resolve `name` and record `caller`'s call to it as ONE act.
    ///
    /// One act because two leave a window. Between a lookup that found the
    /// callee and a record written afterwards, the callee can depart: `leave`
    /// sweeps a table that does not mention the call yet, the record lands
    /// after the sweep, and the caller is left waiting for ever on a
    /// connection that has gone — while the entry holds the caller's share of
    /// the bound until the caller itself departs. Both are the failure this
    /// table exists to remove, so the lookup and the record share the lock
    /// that `leave` also takes.
    ///
    /// Record the resolved unique name so only the original callee
    /// may reply, even if the well-known name changes hands.
    ///
    /// Refused rather than trimmed at the bound: dropping an OLD entry to
    /// make room would silently un-track a call that is still outstanding, so
    /// that caller would go back to waiting for ever — the failure this table
    /// exists to remove, reintroduced by the mechanism meant to bound it.
    ///
    /// A serial this caller already has outstanding is refused too, which the
    /// specification asks for anyway — a serial is unique among a
    /// connection's undelivered messages — and which this table needs. With a
    /// duplicate allowed, `(caller, serial)` stops naming ONE call: two
    /// answers carry the same `reply_serial` to a client that cannot tell
    /// them apart, and `forget_reply`, which un-records a call that could not
    /// be sent, could remove the wrong one and leave a live call untracked.
    pub fn route_expecting(
        &self,
        name: &str,
        caller: &str,
        serial: u32,
        identity: &Identity,
        own: Option<&str>,
    ) -> Routing {
        let Ok(mut directory) = self.directory.lock() else {
            return Routing::Absent;
        };
        if !Self::permitted_by(&directory, identity, own, name, policy::may_talk) {
            return Routing::Absent;
        }
        let Some(unique) = Self::resolve(&directory, name) else {
            return Routing::Absent;
        };
        let Some(peer) = directory.peers.iter().find(|peer| peer.unique == unique) else {
            return Routing::Absent;
        };
        let Ok(outbox) = peer.outbox.try_clone() else {
            return Routing::NoMemory;
        };
        let (Some(caller), Some(callee)) = (PeerName::copy(caller), PeerName::copy(unique)) else {
            return Routing::Absent;
        };
        let mut held = 0_usize;
        for call in directory.pending.iter() {
            if call.caller != caller {
                continue;
            }
            if call.serial == serial {
                return Routing::Repeated;
            }
            held = held.saturating_add(1);
        }
        if held >= MAX_PENDING_REPLIES {
            return Routing::TooMany;
        }

        let call = Pending {
            caller,
            serial,
            callee,
        };
        let Directory {
            pending, storage, ..
        } = &mut *directory;
        if allocation::push_in(storage, pending, call).is_err() {
            return Routing::NoMemory;
        }
        Routing::Ready(outbox)
    }

    /// Un-record a call that was recorded and then never delivered.
    ///
    /// Recording precedes the queue push so that an answer cannot reach the
    /// table before the question does, which means every path that fails
    /// AFTER it has to undo it. Left in place the entry is a call nobody will
    /// ever answer: it holds the caller's share of the bound for the life of
    /// the connection, and since a relay can fail because a THIRD peer filled
    /// the callee's queue, one peer could otherwise spend another's whole
    /// allowance and leave it unable to call anyone.
    pub fn forget_reply(&self, caller: &str, serial: u32) {
        if let Ok(mut directory) = self.directory.lock() {
            if let Some(at) = directory
                .pending
                .iter()
                .position(|call| call.serial == serial && call.caller.matches(caller))
            {
                directory.pending.swap_remove(at);
            }
        }
    }

    /// Whether `replier` is the peer `to` is waiting on for `reply_serial`,
    /// consuming the record if so.
    ///
    /// Consumed, so a serial answers ONCE: a second reply carrying the same
    /// serial is as forged as a first one from the wrong peer, and a caller
    /// that has already been answered has nothing outstanding to confuse.
    pub fn claim_reply(&self, replier: &str, to: &str, reply_serial: u32) -> bool {
        let Ok(mut directory) = self.directory.lock() else {
            return false;
        };
        let found = directory.pending.iter().position(|call| {
            call.serial == reply_serial && call.caller.matches(to) && call.callee.matches(replier)
        });
        match found {
            Some(at) => {
                directory.pending.swap_remove(at);
                true
            }
            None => false,
        }
    }

    /// Remove a connection, and report the calls that will now never be
    /// answered.
    ///
    /// Silent if it never said `Hello`. The departing connection's own
    /// outstanding calls are dropped without ceremony — there is nobody left
    /// to deliver an error to — while the calls made TO it are what comes
    /// back, each with the outbox its error has to reach.
    ///
    /// Its well-known names are given up in the same act, and the handovers
    /// come back with the abandoned calls. All three under the one lock: a
    /// connection that had stopped routing but still held a name, or still
    /// routed and had given one up, is a window in which a message goes to a
    /// socket nobody is reading.
    #[must_use = "the abandoned calls have to be answered, or their callers wait for ever"]
    pub fn leave(&self, unique: &str) -> Departure {
        let mut abandoned = Vec::new();
        let mut handovers = Vec::new();
        let mut unique_lost = false;
        let mut unreported = 0usize;
        let mut missed = 0usize;
        if let Ok(mut directory) = self.directory.lock() {
            (handovers, missed) = Self::abandon_names(&mut directory, unique);
            if let Some(at) = directory
                .peers
                .iter()
                .position(|peer| peer.unique == unique)
            {
                directory.peers.swap_remove(at);
                unique_lost = true;
            }
            // Retain the other peers' records and their capacity in place.
            let Directory {
                pending,
                peers,
                storage,
                ..
            } = &mut *directory;
            pending.retain(|call| {
                if call.caller.matches(unique) {
                    return false;
                }
                if !call.callee.matches(unique) {
                    return true;
                }
                if let Some(peer) = peers.iter().find(|peer| call.caller.matches(&peer.unique)) {
                    let notice = peer.outbox.try_clone().map(|outbox| Abandoned {
                        outbox,
                        caller: call.caller,
                        serial: call.serial,
                    });
                    if !notice.is_ok_and(|notice| {
                        allocation::push_in(storage, &mut abandoned, notice).is_ok()
                    }) {
                        // The pending entry must go even if its NoReply
                        // cannot be queued. Wake only that waiting caller.
                        peer.outbox.end_wait();
                        unreported = unreported.saturating_add(1);
                    }
                }
                false
            });
        }
        if missed != 0 {
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr().lock(),
                "td-busd: no memory for {missed} name changes on departure of {unique}"
            );
        }
        if unreported != 0 {
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr().lock(),
                "td-busd: no memory for {unreported} abandoned call notices"
            );
        }
        Departure {
            unique_lost,
            abandoned,
            handovers,
        }
    }

    #[cfg(test)]
    pub(crate) fn allow_directory_growth(&self, attempts: usize) {
        self.directory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .storage = Alloc::new(attempts);
    }

    #[cfg(test)]
    pub(crate) fn pending_replies(&self) -> usize {
        self.directory
            .lock()
            .map(|directory| directory.pending.len())
            .unwrap_or(0)
    }

    /// `RequestName`. The caller asks for a well-known name; this says what
    /// it got.
    ///
    /// The specification's four answers and its three flags, with one
    /// addition: a queue that is FULL answers `Exists`. That is the same
    /// answer `DO_NOT_QUEUE` gets, and it is the truthful one -- the name is
    /// taken and this caller does not have it -- where inventing a fifth code
    /// would tell a client library something it has no branch for.
    ///
    /// Validation and policy are the transport's, not this function's: a name
    /// this reaches is already well-formed and already permitted, because
    /// deciding either here would put a spelling rule and a confinement rule
    /// in the directory rather than beside the rules they belong with.
    ///
    /// The handover comes back with the answer, and carries the DISPLACED
    /// holder as well as the new one. A draft reported only the new owner, so
    /// a peer whose name had been taken from it under `ALLOW_REPLACEMENT` was
    /// never told: it went on believing it held a name that now routed
    /// somewhere else, which is the one thing `NameLost` exists to prevent.
    pub fn request_name(
        &self,
        unique: &str,
        name: &str,
        flags: u32,
    ) -> Result<(Requested, Option<Handover>), allocation::Error> {
        let Ok(mut directory) = self.directory.lock() else {
            return Ok((Requested::Exists, None));
        };
        Self::request_name_locked(&mut directory, unique, name, flags, None)
    }

    /// Cross the reserved portal-name boundary and claim the name as one
    /// atomic directory operation. The transport re-proves `process` from
    /// the requesting socket, including its start time.
    pub(crate) fn request_portal_name(
        &self,
        process: Caller,
        unique: &str,
        name: &str,
        flags: u32,
    ) -> PortalRequested {
        let Ok(mut directory) = self.directory.lock() else {
            return PortalRequested::Unavailable;
        };
        let authorized = crate::name::valid_well_known_name(name)
            && policy::is_portal_service_name(name)
            && directory.portal.as_ref().is_some_and(|portal| {
                portal.process == process && portal.names.iter().any(|held| held == name)
            });
        if !authorized {
            return PortalRequested::Unauthorized;
        }
        match Self::request_name_locked(&mut directory, unique, name, flags, Some(process)) {
            Ok((requested, handover)) => PortalRequested::Requested(requested, handover),
            Err(_) => PortalRequested::NoMemory,
        }
    }

    fn request_name_locked(
        directory: &mut Directory,
        unique: &str,
        name: &str,
        flags: u32,
        portal: Option<Caller>,
    ) -> Result<(Requested, Option<Handover>), allocation::Error> {
        let allow_replacement = flags & NAME_FLAG_ALLOW_REPLACEMENT != 0;
        let replace_existing = flags & NAME_FLAG_REPLACE_EXISTING != 0;
        let do_not_queue = flags & NAME_FLAG_DO_NOT_QUEUE != 0;

        // Names this connection already holds or waits for, NOT counting this
        // one. A caller asking again about a name it is already in the queue
        // for is not asking for another name, so counting it would make the
        // bound depend on how many times a client repeated itself.
        let held_elsewhere = directory
            .owned
            .iter()
            .filter(|owned| owned.name != name)
            .flat_map(|owned| owned.queue.iter())
            .filter(|claim| claim.unique.matches(unique))
            .count();

        let storage = &directory.storage;
        let peer = PeerName::copy(unique).ok_or(allocation::Error)?;
        let incoming = Claim {
            unique: peer,
            portal,
            allow_replacement,
            do_not_queue,
        };
        let Some(owned) = directory.owned.iter_mut().find(|owned| owned.name == name) else {
            if held_elsewhere >= MAX_NAMES_PER_CONNECTION {
                return Ok((Requested::Exists, None));
            }
            let mut queue = Vec::new();
            // Most services have only an owner. Grow for waiters on demand.
            allocation::reserve_vec_exact(storage, &mut queue, 1)?;
            allocation::push_in(storage, &mut queue, incoming)?;
            let owned = Owned {
                name: allocation::string_in(storage, name)?,
                queue,
            };
            let handover = Handover::prepare(storage, name, None, Some(peer))?;
            allocation::push_in(storage, &mut directory.owned, owned)?;
            return Ok((Requested::PrimaryOwner, Some(handover)));
        };
        let mine = owned
            .queue
            .iter()
            .position(|claim| claim.unique.matches(unique));

        // Already the holder: the flags are updated in place, which is what
        // asking again is for, and nothing changes hands.
        if mine == Some(0) {
            let Some(claim) = owned.queue.first_mut() else {
                return Ok((Requested::Exists, None));
            };
            *claim = incoming;
            return Ok((Requested::AlreadyOwner, None));
        }

        // The bound is charged when this connection joins a name it was not
        // already part of — including by DISPLACING the holder. A draft
        // checked it only on the queueing path, so a peer could hold any
        // number of names by taking them from consenting owners.
        if mine.is_none() && held_elsewhere >= MAX_NAMES_PER_CONNECTION {
            return Ok((Requested::Exists, None));
        }

        // Replacement is decided BEFORE the caller's existing place in the
        // queue is, which is the reference daemon's order and matters: a
        // client that queued and then asked again with `REPLACE_EXISTING`
        // means to take the name now, and a draft that answered "still
        // queued" left it waiting on a holder that had agreed to be
        // replaced.
        if let Some(holder) = owned
            .queue
            .first()
            .filter(|holder| replace_existing && holder.allow_replacement)
        {
            let handover = Handover::prepare(storage, name, Some(holder.unique), Some(peer))?;
            // A returning waiter frees its old place. A new owner of a
            // full queue displaces the holder without requeueing it.
            let requeue =
                !holder.do_not_queue && (mine.is_some() || owned.queue.len() < MAX_NAME_QUEUE);
            if let Some(at) = mine {
                let Some(front) = owned.queue.get_mut(..=at) else {
                    return Ok((Requested::Exists, None));
                };
                let Some(waiter) = front.last_mut() else {
                    return Ok((Requested::Exists, None));
                };
                *waiter = incoming;
                front.rotate_right(1);
                if !requeue {
                    owned.queue.remove(1);
                }
            } else if requeue {
                allocation::push_in(storage, &mut owned.queue, incoming)?;
                owned.queue.rotate_right(1);
            } else if let Some(front) = owned.queue.first_mut() {
                *front = incoming;
            }
            return Ok((Requested::PrimaryOwner, Some(handover)));
        }

        // A caller that will not wait does not stay waiting. Asking again
        // with `DO_NOT_QUEUE` is how a client leaves a queue it joined, and
        // leaving it in would answer `EXISTS` to a peer this broker still had
        // down as a future owner.
        if do_not_queue {
            if let Some(mine) = mine {
                owned.queue.remove(mine);
            }
            return Ok((Requested::Exists, None));
        }

        match mine {
            Some(mine) => {
                let Some(claim) = owned.queue.get_mut(mine) else {
                    return Ok((Requested::Exists, None));
                };
                *claim = incoming;
                Ok((Requested::InQueue, None))
            }
            None => {
                if owned.queue.len() >= MAX_NAME_QUEUE {
                    return Ok((Requested::Exists, None));
                }
                allocation::push_in(storage, &mut owned.queue, incoming)?;
                Ok((Requested::InQueue, None))
            }
        }
    }

    /// Remove every reserved-name claim the replacement activation no longer
    /// authorizes. This covers both current owners and queued successors, so
    /// neither can outlive the exact process-and-name capability that created
    /// it.
    fn revoke_portal_claims(
        storage: &Alloc,
        owned_names: &mut Vec<Owned>,
        process: Caller,
        names: &[String],
    ) -> Result<Vec<Handover>, allocation::Error> {
        // Prepare every ownership notice before revoking a single grant.
        let mut handovers = Vec::new();
        let allowed = |owned: &Owned| names.contains(&owned.name);
        for owned in owned_names
            .iter()
            .filter(|owned| policy::is_portal_service_name(&owned.name))
        {
            let before = owned.queue.first();
            let after = if allowed(owned) {
                owned
                    .queue
                    .iter()
                    .find(|claim| claim.portal == Some(process))
            } else {
                None
            };
            let lost = before.map(|claim| claim.unique);
            let gained = after.map(|claim| claim.unique);
            if lost != gained {
                let change = Handover::prepare(storage, &owned.name, lost, gained)?;
                allocation::push_in(storage, &mut handovers, change)?;
            }
        }
        for at in (0..owned_names.len()).rev() {
            let Some(owned) = owned_names.get_mut(at) else {
                continue;
            };
            if !policy::is_portal_service_name(&owned.name) {
                continue;
            }
            let name_allowed = allowed(owned);
            owned
                .queue
                .retain(|claim| name_allowed && claim.portal == Some(process));
            if owned.queue.is_empty() {
                owned_names.swap_remove(at);
            }
        }
        Ok(handovers)
    }

    /// `ReleaseName`, with the handover it caused if the caller was holding
    /// the name.
    ///
    /// Leaving a QUEUE is a release too, and answers `Done`: the caller no
    /// longer wants the name, which is what it asked for. `NotOwner` is for a
    /// caller that was never in the queue at all -- the specification's
    /// distinction is between "not yours" and "nobody's", not between owning
    /// and waiting.
    pub fn release_name(
        &self,
        unique: &str,
        name: &str,
    ) -> Result<(Released, Option<Handover>), allocation::Error> {
        let Ok(mut directory) = self.directory.lock() else {
            return Ok((Released::NonExistent, None));
        };
        let Directory {
            storage,
            owned: owned_names,
            ..
        } = &mut *directory;
        let Some(at) = owned_names.iter().position(|owned| owned.name == name) else {
            return Ok((Released::NonExistent, None));
        };
        // The index is needed below to drop an emptied entry, so this one is
        // taken by index and re-borrowed rather than found twice.
        let Some(owned) = owned_names.get_mut(at) else {
            return Ok((Released::NonExistent, None));
        };
        let Some(mine) = owned
            .queue
            .iter()
            .position(|claim| claim.unique.matches(unique))
        else {
            return Ok((Released::NotOwner, None));
        };
        if mine != 0 {
            owned.queue.remove(mine);
            return Ok((Released::Done, None));
        }
        let (name, gained) = match owned.queue.get(1) {
            Some(next) => (allocation::string_in(storage, name)?, Some(next.unique)),
            None => (std::mem::take(&mut owned.name), None),
        };
        let lost = Some(owned.queue.remove(mine).unique);
        if owned.queue.is_empty() {
            owned_names.swap_remove(at);
        }
        Ok((Released::Done, Some(Handover { name, lost, gained })))
    }

    /// Every well-known name this connection holds or waits for, given up.
    ///
    /// Called under the directory lock by `leave`, so a departing connection
    /// stops routing and stops owning as one act.
    fn abandon_names(directory: &mut Directory, unique: &str) -> (Vec<Handover>, usize) {
        let mut missed = 0usize;
        let mut handovers = Vec::new();
        for owned in &mut directory.owned {
            let Some(mine) = owned
                .queue
                .iter()
                .position(|claim| claim.unique.matches(unique))
            else {
                continue;
            };
            let removed = owned.queue.remove(mine);
            if mine != 0 {
                continue;
            }
            let admission = &directory.storage;
            let handover = match owned.queue.first() {
                None => Ok(Handover {
                    name: std::mem::take(&mut owned.name),
                    lost: Some(removed.unique),
                    gained: None,
                }),
                Some(next) => allocation::string_in(admission, &owned.name).map(|name| Handover {
                    name,
                    lost: Some(removed.unique),
                    gained: Some(next.unique),
                }),
            };
            if handover
                .and_then(|change| allocation::push_in(admission, &mut handovers, change))
                .is_err()
            {
                missed = missed.saturating_add(1);
            }
        }
        // Descend so swapping the last name cannot skip an empty queue.
        for at in (0..directory.owned.len()).rev() {
            if directory
                .owned
                .get(at)
                .is_some_and(|owned| owned.queue.is_empty())
            {
                directory.owned.swap_remove(at);
            }
        }
        (handovers, missed)
    }

    /// The connection holding `name`, if it is a well-known one somebody
    /// holds.
    fn holder<'a>(directory: &'a Directory, name: &str) -> Option<&'a str> {
        directory
            .owned
            .iter()
            .find(|owned| owned.name == name)
            .and_then(|owned| owned.queue.first())
            .and_then(|claim| claim.unique.as_str())
    }

    /// The unique name behind a destination: itself if it is one, the
    /// holder's if it is a well-known name somebody holds.
    pub fn owner_of(&self, name: &str) -> Option<PeerName> {
        let directory = self.directory.lock().ok()?;
        PeerName::copy(Self::resolve(&directory, name)?)
    }

    fn resolve<'a>(directory: &'a Directory, name: &str) -> Option<&'a str> {
        if name.starts_with(':') {
            return directory
                .peers
                .iter()
                .find(|peer| peer.unique == name)
                .map(|peer| peer.unique.as_str());
        }
        Self::holder(directory, name)
    }

    /// Whether a policy admits `target` either directly or as the current
    /// holder of an admitted well-known name.
    ///
    /// The alias lookup shares the directory lock with the state it
    /// qualifies. Losing the well-known name therefore loses permission to
    /// address its former holder by unique name before a route can observe
    /// the new state.
    fn permitted_by(
        directory: &Directory,
        identity: &Identity,
        own: Option<&str>,
        target: &str,
        permits: fn(&Identity, Option<&str>, &str) -> bool,
    ) -> bool {
        permits(identity, own, target)
            || directory.owned.iter().any(|owned| {
                owned
                    .queue
                    .first()
                    .is_some_and(|claim| claim.unique.matches(target))
                    && permits(identity, own, &owned.name)
            })
    }

    /// Whether this caller may learn that `target` exists, including the
    /// current unique-name holder of a visible well-known name.
    pub fn may_see(&self, identity: &Identity, own: Option<&str>, target: &str) -> bool {
        let Ok(directory) = self.directory.lock() else {
            return false;
        };
        Self::permitted_by(&directory, identity, own, target, policy::may_see)
    }

    /// Whether this caller may address `target`, with the same current-holder
    /// alias rule as visibility. Routing repeats this decision under the lock
    /// that resolves the destination.
    pub fn may_talk(&self, identity: &Identity, own: Option<&str>, target: &str) -> bool {
        let Ok(directory) = self.directory.lock() else {
            return false;
        };
        Self::permitted_by(&directory, identity, own, target, policy::may_talk)
    }

    /// Filter both the names and the aliases they grant under the same
    /// lock. A handover must not mix two different sets of permissions.
    pub fn visible_names(
        &self,
        storage: &Alloc,
        identity: &Identity,
        own: Option<&str>,
    ) -> Result<NameSnapshot, allocation::Error> {
        let mut names = NameSnapshot::default();
        let Ok(directory) = self.directory.lock() else {
            return Ok(names);
        };
        let services = || {
            directory.owned.iter().filter_map(|service| {
                let primary = service.queue.first()?;
                policy::may_see(identity, own, &service.name)
                    .then_some((service.name.as_str(), primary))
            })
        };

        // One flag per live peer, in directory order. Only
        // the primary holder of an admitted service inherits its grant.
        let mut visible = [false; MAX_CONNECTIONS];
        let visible = visible
            .get_mut(..directory.peers.len())
            .ok_or(allocation::Error)?;
        for (slot, peer) in visible.iter_mut().zip(&directory.peers) {
            *slot = policy::may_see(identity, own, &peer.unique);
        }
        let mut count = 0usize;
        let mut bytes = 0usize;
        for (name, primary) in services() {
            count = count.checked_add(1).ok_or(allocation::Error)?;
            bytes = bytes.checked_add(name.len()).ok_or(allocation::Error)?;
            if !matches!(identity, Identity::Unconfined) {
                if let Some((slot, _)) = visible
                    .iter_mut()
                    .zip(&directory.peers)
                    .find(|(_, peer)| primary.unique.matches(&peer.unique))
                {
                    *slot = true;
                }
            }
        }
        let unique = || {
            directory
                .peers
                .iter()
                .zip(visible.iter())
                .filter_map(|(peer, &seen)| seen.then_some(peer.unique.as_str()))
        };
        let mut peers = 0usize;
        for name in unique() {
            peers += 1;
            bytes = bytes.checked_add(name.len()).ok_or(allocation::Error)?;
        }
        let count = count.checked_add(peers).ok_or(allocation::Error)?;
        allocation::reserve_vec_exact(storage, &mut names.spans, count)?;
        allocation::reserve_string_in(storage, &mut names.text, bytes)?;
        for name in unique().chain(services().map(|(name, _)| name)) {
            let start = names.text.len();
            allocation::push_str_in(storage, &mut names.text, name)?;
            allocation::push_in(storage, &mut names.spans, (start, names.text.len()))?;
        }
        drop(directory);
        let unique = names.spans.get_mut(..peers).ok_or(allocation::Error)?;
        unique.sort_unstable_by_key(|&(start, end)| {
            names
                .text
                .get(start..end)
                .and_then(unique_index)
                .unwrap_or(u32::MAX)
        });
        Ok(names)
    }

    /// How many connections want `name`, its holder included.
    ///
    /// The queue's length is not visible from the wire — a peer is told its
    /// own place and nothing else — so the bound on it can only be pinned by
    /// asking the directory.
    #[cfg(test)]
    pub(crate) fn wanting(&self, name: &str) -> usize {
        self.directory.lock().ok().map_or(0, |directory| {
            directory
                .owned
                .iter()
                .find(|owned| owned.name == name)
                .map_or(0, |owned| owned.queue.len())
        })
    }

    /// Whether this connection holds `name` as its primary owner.
    #[cfg(test)]
    pub(crate) fn holds(&self, unique: &str, name: &str) -> bool {
        let Ok(directory) = self.directory.lock() else {
            return false;
        };
        Self::holder(&directory, name) == Some(unique)
    }

    /// The outbox a message addressed to `name` should go to.
    ///
    /// A well-known name is resolved to whoever holds it, which is the whole
    /// point of holding one.
    pub fn route(&self, name: &str) -> Option<SharedOutbox> {
        self.lookup(name, false)
    }

    /// A consumed reply record leaves no future departure to wake the caller.
    pub fn route_reply(&self, name: &str) -> Option<SharedOutbox> {
        self.lookup(name, true)
    }

    fn lookup(&self, name: &str, waiting: bool) -> Option<SharedOutbox> {
        let directory = self.directory.lock().ok()?;
        let unique = Self::resolve(&directory, name)?;
        let peer = directory.peers.iter().find(|peer| peer.unique == unique)?;
        match peer.outbox.try_clone() {
            Ok(outbox) => Some(outbox),
            Err(_) => {
                if waiting {
                    peer.outbox.end_wait();
                }
                None
            }
        }
    }

    /// Route an ordinary directed message only while the destination is in
    /// the caller's talk set. A holder's unique name is an alias for a
    /// permitted well-known name only for as long as it holds that name.
    pub fn route_authorized(
        &self,
        name: &str,
        identity: &Identity,
        own: Option<&str>,
    ) -> Option<SharedOutbox> {
        let directory = self.directory.lock().ok()?;
        if !Self::permitted_by(&directory, identity, own, name, policy::may_talk) {
            return None;
        }
        let unique = Self::resolve(&directory, name)?;
        directory
            .peers
            .iter()
            .find(|peer| peer.unique == unique)
            .and_then(|peer| peer.outbox.try_clone().ok())
    }

    /// The uid and pid behind a name, as the KERNEL reported them when the
    /// connection was accepted — not as the peer describes itself. That is the
    /// whole value of the answer: a confined application asking who is on the
    /// other end of a call is asking the kernel, through the broker.
    pub fn credentials(&self, name: &str) -> Option<(u32, i32)> {
        let directory = self.directory.lock().ok()?;
        let unique = Self::resolve(&directory, name)?;
        directory
            .peers
            .iter()
            .find(|peer| peer.unique == unique)
            .map(|peer| (peer.uid, peer.pid))
    }

    /// Everything `GetConnectionCredentials` reports about a name, under ONE
    /// lock.
    ///
    /// Two lookups would let the name change hands between them and answer
    /// with one peer's uid and pid beside another peer's application id --
    /// and `td.AppId` means "the broker established that this connection is
    /// this application", which is exactly the claim a mixed answer would
    /// make falsely.
    pub fn about(
        &self,
        storage: &Alloc,
        name: &str,
    ) -> Result<Option<Credentials>, allocation::Error> {
        let Ok(directory) = self.directory.lock() else {
            return Ok(None);
        };
        let Some(unique) = Self::resolve(&directory, name) else {
            return Ok(None);
        };
        directory
            .peers
            .iter()
            .find(|peer| peer.unique == unique)
            .map(|peer| {
                Ok(Credentials {
                    uid: peer.uid,
                    pid: peer.pid,
                    app_id: peer
                        .identity
                        .app_id()
                        .map(|id| allocation::string_in(storage, id))
                        .transpose()?,
                })
            })
            .transpose()
    }

    /// Every unique name currently on the bus, in the order they joined.
    ///
    /// The unique half of `all_names`, kept for the tests that need to watch
    /// a connection join or leave without a well-known name confusing the
    /// question.
    #[cfg(test)]
    pub(crate) fn names(&self) -> Vec<String> {
        let mut names = match self.directory.lock() {
            Ok(directory) => directory
                .peers
                .iter()
                .map(|peer| peer.unique.clone())
                .collect::<Vec<String>>(),
            Err(_) => Vec::new(),
        };
        names.sort_by_key(|name| unique_index(name).unwrap_or(u32::MAX));
        names
    }

    /// Disconnect whoever is holding the most, which is what applications/bus.md asks for when
    /// the BUS's ceiling is reached: refusing everyone would punish the peers
    /// a policy failure elsewhere has already inconvenienced.
    pub fn relieve_largest(&self) -> Option<PeerName> {
        // The victim is chosen under the directory lock and dealt with
        // WITHOUT it. `close_and_settle` waits, briefly, for the victim's
        // writer; doing that with the directory held would stop every route,
        // join and leave on the bus for the duration — a global stall taken
        // in exactly the degraded state that most needs the bus to keep
        // moving.
        let (name, outbox) = {
            let directory = self.directory.lock().ok()?;
            // Each `pending()` takes its own outbox's lock, so these are samples
            // taken at slightly different instants rather than one consistent
            // snapshot — making them consistent would mean holding every queue
            // lock at once, which is a lock-ordering problem far worse than the
            // one it would solve. The residual is that a peer which is no longer
            // THE largest can still be chosen, which is unfairness rather than
            // unsoundness. The one outcome worth ruling out is disconnecting a
            // peer that is holding NOTHING, so the choice is re-read before it is
            // acted on: if the pressure resolved itself in the meantime, nobody is
            // relieved and the caller's retry finds the room anyway.
            let worst = directory
                .peers
                .iter()
                .max_by_key(|peer| peer.outbox.pending())?;
            if worst.outbox.pending() == 0 {
                return None;
            }
            (
                PeerName::copy(&worst.unique),
                worst.outbox.try_clone().ok()?,
            )
        };
        outbox.close_and_settle(SETTLE);
        name
    }

    /// Relieve the connection holding the most descriptor attachments when
    /// the broker-wide open-descriptor budget is full. Without this analogue
    /// of the byte remedy, stalled recipient writers spend the budget and the
    /// next unrelated sender is the connection refused for it.
    pub fn relieve_largest_descriptors(&self) -> Option<()> {
        let outbox = {
            let directory = self.directory.lock().ok()?;
            let worst = directory
                .peers
                .iter()
                .max_by_key(|peer| peer.outbox.pending_descriptors())?;
            if worst.outbox.pending_descriptors() == 0 {
                return None;
            }
            worst.outbox.try_clone().ok()?
        };
        outbox.close_and_settle(SETTLE);
        Some(())
    }

    #[cfg(test)]
    pub(crate) fn queued_bytes(&self) -> usize {
        self.total_outgoing.load(Ordering::Acquire)
    }
}

/// The N of a `:1.N`, for ordering names the way they were handed out. A name
/// this does not understand sorts last rather than panicking a listing.
fn unique_index(name: &str) -> Option<u32> {
    name.strip_prefix(":1.")?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Bus {
        pub(crate) fn outbox_for(
            &self,
            stream: UnixStream,
            share: DescriptorCounter,
        ) -> SharedOutbox {
            let owners = allocation::Budget::new(usize::MAX).unwrap();
            self.try_outbox_for(&owners, stream, share).unwrap()
        }
    }

    fn pair() -> (UnixStream, UnixStream) {
        UnixStream::pair().expect("socketpair")
    }

    /// A key share nothing else draws on.
    fn fresh_share() -> DescriptorCounter {
        counter(0)
    }

    fn counter(count: usize) -> DescriptorCounter {
        let storage = allocation::Budget::new(usize::MAX).unwrap();
        DescriptorCounter::new(&storage, AtomicUsize::new(count)).unwrap()
    }

    #[test]
    fn refused_match_growth_preserves_previous_rules_and_their_charge() {
        let bus = Bus::new();
        let (_peer, server) = pair();
        let outbox = bus.outbox_for(server, fresh_share());
        let name = bus.join(&outbox, 1000, 5011).unwrap();
        let text = "type='signal'";
        let add = || bus.add_match(&name, text.len(), Rule::parse(text).unwrap());
        bus.allow_directory_growth(1);
        add().unwrap();
        let capacity = bus.directory.lock().unwrap().peers[0].matches.capacity();
        for _ in 1..capacity {
            add().unwrap();
        }
        assert_eq!(add(), Err(MatchChange::NoMemory));
        let check = || {
            let directory = bus.directory.lock().unwrap();
            let peer = &directory.peers[0];
            assert_eq!(peer.matches.len(), capacity);
            assert_eq!(peer.match_bytes, capacity * text.len());
        };
        check();
        bus.remove_match(&name, &Rule::parse(text).unwrap())
            .unwrap();
        add().unwrap();
        check();
    }

    #[test]
    fn a_maximum_peer_name_needs_no_separate_reservation() {
        let bus = Bus::new();
        let service = "org.example.Wide";
        let first = format!(":1.{}", u32::MAX);
        assert_eq!(first.len(), UNIQUE_NAME_BYTES);
        bus.allow_directory_growth(4);
        assert_eq!(
            bus.request_name(&first, service, 0).unwrap().0,
            Requested::PrimaryOwner
        );
        bus.allow_directory_growth(1);
        assert_eq!(
            bus.request_name(":1.1", service, 0).unwrap().0,
            Requested::InQueue
        );
        bus.allow_directory_growth(0);
        assert!(bus.release_name(&first, service).is_err());
        assert!(bus.holds(&first, service));
        assert_eq!(bus.wanting(service), 2);
        bus.allow_directory_growth(1);
        let (released, change) = bus.release_name(&first, service).unwrap();
        assert_eq!(released, Released::Done);
        assert_eq!(change.unwrap().lost(), Some(first.as_str()));
        assert!(bus.holds(":1.1", service));
    }

    #[test]
    fn refused_queue_growth_leaves_no_waiter_or_replacement() {
        let bus = Bus::new();
        let name = "org.example.Queue";
        // Queue, service name, notice name, then the directory slot.
        for attempts in 0..4 {
            bus.allow_directory_growth(attempts);
            assert!(bus
                .request_name(":1.1", name, NAME_FLAG_ALLOW_REPLACEMENT)
                .is_err());
            assert_eq!(bus.wanting(name), 0);
        }
        bus.allow_directory_growth(usize::MAX);
        bus.request_name(":1.1", name, NAME_FLAG_ALLOW_REPLACEMENT)
            .unwrap();
        let capacity = bus.directory.lock().unwrap().owned[0].queue.capacity();
        assert!(capacity < MAX_NAME_QUEUE);
        for index in 2..=capacity {
            assert_eq!(
                bus.request_name(&format!(":1.{index}"), name, 0).unwrap().0,
                Requested::InQueue
            );
        }
        // A replacement also needs the notice name before the queue grows.
        for (flags, needed) in [(0, 1), (NAME_FLAG_REPLACE_EXISTING, 2)] {
            for attempts in 0..needed {
                bus.allow_directory_growth(attempts);
                assert!(bus.request_name(":1.100", name, flags).is_err());
                assert!(bus.holds(":1.1", name));
                assert_eq!(bus.wanting(name), capacity);
            }
        }

        bus.allow_directory_growth(2);
        let (outcome, change) = bus
            .request_name(":1.100", name, NAME_FLAG_REPLACE_EXISTING)
            .unwrap();
        assert_eq!(outcome, Requested::PrimaryOwner);
        assert_eq!(change.unwrap().lost(), Some(":1.1"));
        assert_eq!(bus.wanting(name), capacity + 1);
    }

    #[test]
    fn refused_replacement_preserves_holder_and_wait_order() {
        let bus = Bus::new();
        let service = "org.example.Service";
        let claim = |peer, flags| bus.request_name(peer, service, flags);
        assert_eq!(
            claim(":1.1", NAME_FLAG_ALLOW_REPLACEMENT).unwrap().0,
            Requested::PrimaryOwner
        );
        assert_eq!(claim(":1.2", 0).unwrap().0, Requested::InQueue);
        assert_eq!(claim(":1.3", 0).unwrap().0, Requested::InQueue);

        // Refuse the notice name when a waiter asks to displace the owner.
        bus.allow_directory_growth(0);
        assert!(claim(":1.3", NAME_FLAG_REPLACE_EXISTING).is_err());
        assert!(bus.holds(":1.1", service));

        bus.allow_directory_growth(0);
        assert!(bus.release_name(":1.1", service).is_err());
        assert!(bus.holds(":1.1", service));
        assert_eq!(bus.wanting(service), 3);
        bus.allow_directory_growth(2);
        assert_eq!(bus.release_name(":1.1", service).unwrap().0, Released::Done);
        assert!(bus.holds(":1.2", service));
        assert_eq!(bus.release_name(":1.2", service).unwrap().0, Released::Done);
        assert!(bus.holds(":1.3", service));
    }

    #[test]
    fn refused_pending_growth_keeps_earlier_replies_and_serves_the_next_call() {
        let bus = Bus::new();
        // Exercise the two longest unique names the broker can issue.
        bus.directory.lock().unwrap().next = u32::MAX - 2;
        let (_client, server) = pair();
        let caller = bus.outbox_for(server, fresh_share());
        let caller_name = bus.join(&caller, 1000, 4100).unwrap();
        let (_peer, server) = pair();
        let target = bus.outbox_for(server, fresh_share());
        let callee = bus.join(&target, 1000, 4101).unwrap();
        let record = |serial| {
            bus.route_expecting(
                &callee,
                &caller_name,
                serial,
                &Identity::Unconfined,
                Some(&caller_name),
            )
        };
        bus.allow_directory_growth(1);
        assert!(matches!(record(1), Routing::Ready(_)));
        let capacity = bus.directory.lock().unwrap().pending.capacity();
        for serial in 2..=capacity as u32 {
            assert!(matches!(record(serial), Routing::Ready(_)));
        }
        // The first reservation filled the table and spent the allowance.
        let serial = capacity as u32 + 1;
        assert!(matches!(record(serial), Routing::NoMemory));
        assert_eq!(bus.pending_replies(), capacity);
        assert!(!bus.claim_reply(&callee, &caller_name, serial));
        assert!(!bus.claim_reply(&callee, &format!("{caller_name}0"), 1));
        assert!(bus.claim_reply(&callee, &caller_name, 1));
        assert!(matches!(record(serial), Routing::Ready(_)));
        assert!(bus.claim_reply(&callee, &caller_name, serial));
        for earlier in 2..=capacity as u32 {
            bus.forget_reply(&caller_name, earlier);
        }
        assert_eq!(bus.pending_replies(), 0);
    }

    #[test]
    fn refused_departure_notices_preserve_other_calls_and_name_ownership() {
        let bus = Bus::new();
        let join = |pid| {
            let (client, server) = pair();
            let outbox = bus.outbox_for(server, fresh_share());
            let name = bus.join(&outbox, 1000, pid).unwrap();
            (client, outbox, name)
        };
        let (_a, caller, waiting) = join(4200);
        let (_b, _callee, leaving) = join(4201);
        let (_c, next, other) = join(4202);
        let service = "org.example.Service";
        assert_eq!(
            bus.request_name(&leaving, service, 0).unwrap().0,
            Requested::PrimaryOwner
        );
        assert_eq!(
            bus.request_name(&other, service, 0).unwrap().0,
            Requested::InQueue
        );
        let record = |from: &str, to: &str, serial| {
            assert!(matches!(
                bus.route_expecting(to, from, serial, &Identity::Unconfined, Some(from)),
                Routing::Ready(_)
            ));
        };
        record(&waiting, service, 1);
        record(&leaving, &other, 2);
        record(&other, &waiting, 3);
        bus.allow_directory_growth(0);
        let departure = bus.leave(&leaving);
        assert!(departure.unique_lost);
        assert!(departure.handovers.is_empty());
        assert!(departure.abandoned.is_empty());
        assert!(bus.route(&leaving).is_none());
        assert!(bus.holds(&other, service));
        assert!(matches!(
            caller.push(vec![1]).unwrap_err().why,
            Overflow::Closed
        ));
        assert_eq!(bus.pending_replies(), 1);
        assert!(bus.claim_reply(&waiting, &other, 3));
        assert_eq!(bus.pending_replies(), 0);
        next.push(vec![1]).unwrap();
        next.close();
    }

    #[test]
    fn overlapping_hellos_reserve_distinct_slots_and_cancellation_only_releases_space() {
        let bus = Bus::new();
        let (_client, server) = pair();
        let outbox = bus.outbox_for(server, fresh_share());
        let reserve = |attempts| {
            bus.reserve(
                &Alloc::new(attempts),
                &outbox,
                1000,
                4001,
                &Identity::Unconfined,
            )
        };
        let mut held = vec![reserve(3).unwrap()];
        let capacity = bus.directory.lock().unwrap().peers.capacity();
        for _ in 1..capacity {
            held.push(reserve(2).unwrap());
        }
        assert!(bus.names().is_empty());
        assert!(matches!(reserve(2), Err(RegistrationError::NoMemory)));
        let (cancelled, pending) = held.pop().unwrap();
        drop(pending);
        let (replacement, pending) = reserve(2).unwrap();
        assert_ne!(replacement, cancelled);
        pending.publish().unwrap();
        for (_, pending) in held.into_iter().rev() {
            pending.publish().unwrap();
        }
        assert_eq!(bus.names().len(), capacity);
        assert!(bus.route(&cancelled).is_none());
        assert!(bus.route(&replacement).is_some());
        assert_eq!(bus.directory.lock().unwrap().reserved, 0);
    }

    #[test]
    fn a_filtered_snapshot_never_copies_hidden_names_or_old_holders() {
        let bus = Bus::new();
        bus.directory.lock().unwrap().next = 9;
        let mut sockets = Vec::new();
        for pid in 5000..5004 {
            let (client, server) = pair();
            let outbox = bus.outbox_for(server, fresh_share());
            bus.join(&outbox, 1000, pid).unwrap();
            sockets.push(client);
        }
        let grant = "org.example.Visible";
        let service = "org.example.Visible.One";
        let secret = "org.example.Private";
        bus.request_name(":1.10", service, 0).unwrap();
        bus.request_name(":1.11", service, 0).unwrap();
        bus.request_name(":1.12", secret, 0).unwrap();
        let caller = Identity::Jailed {
            app_id: "fixture".into(),
            instance: "window".into(),
            owned: vec![format!("{grant}.*")],
        };
        let snapshot = |attempts| bus.visible_names(&Alloc::new(attempts), &caller, Some(":1.9"));
        for attempts in 0..2 {
            assert!(snapshot(attempts).is_err());
            assert!(bus.holds(":1.10", service));
        }
        let before = snapshot(2).unwrap();
        bus.release_name(":1.10", service).unwrap();
        let after = snapshot(2).unwrap();
        for (names, owner) in [(before, ":1.10"), (after, ":1.11")] {
            assert_eq!(names.iter().collect::<Vec<_>>(), [":1.9", owner, service]);
            assert_eq!(names.text.len(), ":1.9".len() + owner.len() + service.len());
            assert!(!names.text.contains(secret));
        }
        assert!(bus
            .visible_names(&Alloc::new(0), &Identity::Launcher, None)
            .unwrap()
            .iter()
            .next()
            .is_none());
    }

    #[test]
    fn snapshots_keep_join_order_and_names_across_a_release() {
        let bus = Bus::new();
        bus.directory.lock().unwrap().next = 8;
        let mut sockets = Vec::new();
        for pid in 5000..5003 {
            let (client, server) = pair();
            let outbox = bus.outbox_for(server, fresh_share());
            bus.join(&outbox, 1000, pid).unwrap();
            sockets.push(client);
        }
        // Leaving swaps :1.10 ahead of :1.9 in the directory.
        let _ = bus.leave(":1.8");
        let service = "org.example.Visible";
        bus.request_name(":1.10", service, 0).unwrap();
        let names = bus
            .visible_names(&Alloc::new(2), &Identity::Unconfined, None)
            .unwrap();
        bus.release_name(":1.10", service).unwrap();
        assert_eq!(names.iter().collect::<Vec<_>>(), [":1.9", ":1.10", service]);
        assert_eq!(
            bus.visible_names(&Alloc::new(2), &Identity::Unconfined, None)
                .unwrap()
                .iter()
                .collect::<Vec<_>>(),
            [":1.9", ":1.10"]
        );
    }

    #[test]
    fn refused_application_id_copy_keeps_the_original_credentials() {
        let bus = Bus::new();
        let (_client, server) = pair();
        let outbox = bus.outbox_for(server, fresh_share());
        let identity = Identity::Jailed {
            app_id: "org.example.Application".into(),
            instance: "example".into(),
            owned: Vec::new(),
        };
        let storage = Alloc::UNLIMITED;
        let (name, pending) = bus
            .reserve(&storage, &outbox, 1000, 4000, &identity)
            .unwrap();
        pending.publish().unwrap();
        assert!(bus.about(&Alloc::new(0), &name).is_err());
        let data = bus.about(&Alloc::new(1), &name).unwrap().unwrap();
        assert_eq!(
            (data.uid, data.pid, data.app_id.as_deref()),
            (1000, 4000, Some("org.example.Application"))
        );
    }

    #[test]
    fn a_partial_grant_copy_cannot_register_a_peer() {
        let bus = Bus::new();
        let (_client, server) = pair();
        let outbox = bus.outbox_for(server, fresh_share());
        let identity = Identity::Jailed {
            app_id: "org.example.App".into(),
            instance: "example".into(),
            owned: vec!["org.example.One".into(), "org.example.Two".into()],
        };
        // The grant list, two grants, app and instance, two names and a slot.
        for attempts in 0..8 {
            assert!(matches!(
                bus.reserve(&Alloc::new(attempts), &outbox, 1000, 4001, &identity),
                Err(RegistrationError::NoMemory)
            ));
            let directory = bus.directory.lock().unwrap();
            assert!(directory.peers.is_empty());
            assert_eq!(directory.reserved, 0);
            assert_eq!(directory.next, 1);
        }
        let admission = Alloc::new(8);
        let (name, pending) = bus
            .reserve(&admission, &outbox, 1000, 4001, &identity)
            .unwrap();
        assert_eq!(name, ":1.1");
        pending.publish().unwrap();
        assert_eq!(bus.directory.lock().unwrap().peers[0].identity, identity);
    }

    /// Names are handed out in order and never reused. A recycled name would
    /// let a message addressed to one connection arrive at whoever took its
    /// place — the exact confusion a unique name exists to prevent.
    #[test]
    fn unique_names_count_up_and_are_never_reused() {
        let bus = Bus::new();
        let (_a, sa) = pair();
        let (_b, sb) = pair();
        let first = bus.outbox_for(sa, fresh_share());
        let second = bus.outbox_for(sb, fresh_share());
        assert_eq!(bus.join(&first, 1000, 4001).expect("join"), ":1.1");
        assert_eq!(bus.join(&second, 1000, 4002).expect("join"), ":1.2");
        assert_eq!(bus.names(), vec![":1.1".to_string(), ":1.2".to_string()]);

        assert!(
            bus.leave(":1.1").abandoned.is_empty(),
            "a peer nobody called abandoned somebody"
        );
        assert_eq!(bus.names(), vec![":1.2".to_string()]);
        assert!(bus.route(":1.1").is_none(), "a departed name still routes");

        let (_c, sc) = pair();
        let third = bus.outbox_for(sc, fresh_share());
        assert_eq!(
            bus.join(&third, 1000, 4003).expect("join"),
            ":1.3",
            "a unique name was reused"
        );
    }

    #[test]
    fn a_portal_grant_is_exact_and_replacement_revokes_it() {
        let bus = Bus::new();
        let portal = Caller {
            pid: 4001,
            starttime: 71,
        };
        bus.activate_portal_for_test(portal, vec!["org.freedesktop.portal.Desktop".to_string()])
            .expect("install a portal grant");

        for (process, name) in [
            (
                Caller {
                    pid: portal.pid,
                    starttime: portal.starttime.saturating_add(1),
                },
                "org.freedesktop.portal.Desktop",
            ),
            (portal, "org.freedesktop.impl.portal.FileChooser"),
        ] {
            assert!(matches!(
                bus.request_portal_name(process, ":1.1", name, NAME_FLAG_DO_NOT_QUEUE),
                PortalRequested::Unauthorized
            ));
        }

        assert!(matches!(
            bus.request_portal_name(portal, ":1.1", "org.freedesktop.portal.Desktop", 0),
            PortalRequested::Requested(Requested::PrimaryOwner, Some(_))
        ));
        assert!(matches!(
            bus.request_portal_name(portal, ":1.2", "org.freedesktop.portal.Desktop", 0),
            PortalRequested::Requested(Requested::InQueue, None)
        ));
        assert_eq!(bus.wanting("org.freedesktop.portal.Desktop"), 2);

        let replacement = Caller {
            pid: 4002,
            starttime: 72,
        };
        bus.allow_directory_growth(1);
        assert!(bus
            .activate_portal_for_test(
                replacement,
                vec!["org.freedesktop.portal.Desktop".to_string()]
            )
            .is_err());
        assert_eq!(bus.wanting("org.freedesktop.portal.Desktop"), 2);
        assert!(bus.holds(":1.1", "org.freedesktop.portal.Desktop"));
        assert!(matches!(
            bus.request_portal_name(replacement, ":1.3", "org.freedesktop.portal.Desktop", 0),
            PortalRequested::Unauthorized
        ));
        bus.allow_directory_growth(20);
        let handovers = bus
            .activate_portal_for_test(
                replacement,
                vec!["org.freedesktop.portal.Desktop".to_string()],
            )
            .expect("replace the portal grant");
        assert_eq!(handovers.len(), 1);
        let handover = handovers.first().expect("the revoked owner");
        assert_eq!(handover.name, "org.freedesktop.portal.Desktop");
        assert_eq!(handover.lost(), Some(":1.1"));
        assert_eq!(handover.gained(), None);
        assert_eq!(bus.wanting("org.freedesktop.portal.Desktop"), 0);
        assert!(matches!(
            bus.request_portal_name(
                portal,
                ":1.1",
                "org.freedesktop.portal.Desktop",
                NAME_FLAG_DO_NOT_QUEUE
            ),
            PortalRequested::Unauthorized
        ));
        assert!(matches!(
            bus.request_portal_name(
                replacement,
                ":1.3",
                "org.freedesktop.portal.Desktop",
                NAME_FLAG_DO_NOT_QUEUE
            ),
            PortalRequested::Requested(Requested::PrimaryOwner, Some(_))
        ));
    }

    #[test]
    fn portal_activation_validates_its_own_boundary() {
        let bus = Bus::new();
        let portal = Caller {
            pid: 4001,
            starttime: 71,
        };
        for names in [
            Vec::new(),
            vec!["org.example.NotPortal".to_string()],
            vec!["org.freedesktop.portal".to_string()],
            vec![
                "org.freedesktop.portal.Desktop".to_string(),
                "org.freedesktop.portal.Desktop".to_string(),
            ],
        ] {
            assert!(
                bus.activate_portal_for_test(portal, names).is_err(),
                "the registry accepted an invalid portal capability"
            );
        }
        let too_many = (0..=MAX_NAMES_PER_CONNECTION)
            .map(|at| format!("org.freedesktop.portal.Service{at}"))
            .collect();
        assert!(bus.activate_portal_for_test(portal, too_many).is_err());
        let file = std::fs::File::open("/dev/null").expect("open a harmless descriptor");
        let pidfd: OwnedFd = file.into();
        assert!(bus
            .prepare_portal(
                portal,
                pidfd,
                vec!["org.freedesktop.portal.Desktop".to_string()],
                "not-a-token",
            )
            .is_err());
    }

    /// A queue is bounded in BYTES, and one maximum-sized message always fits.
    /// Both halves matter: the ceiling alone makes a legal large message
    /// undeliverable, and the exception alone is not a bound.
    #[test]
    fn one_connection_queues_to_its_ceiling_and_no_further() {
        let bus = Bus::new();
        let (_client, server) = pair();
        let outbox = bus.outbox_for(server, fresh_share());
        // An empty queue takes anything, however large.
        outbox
            .push(vec![0u8; MAX_OUTGOING_BYTES + 1])
            .expect("an empty queue refused a whole message");
        // And now it is over its ceiling, so the next is refused.
        match outbox.offer(vec![0u8; 1]) {
            Err(Overflow::Connection { .. }) => {}
            other => panic!("a queue past its ceiling accepted more: {other:?}"),
        }
    }

    /// Many tiny messages are bounded by count, which the byte ceiling does
    /// not reach.
    #[test]
    fn a_flood_of_tiny_messages_is_bounded_by_count() {
        let bus = Bus::new();
        let (_client, server) = pair();
        let outbox = bus.outbox_for(server, fresh_share());
        for which in 0..MAX_OUTGOING_MESSAGES {
            if let Err(why) = outbox.offer(vec![0u8; 1]) {
                panic!("frame {which} refused: {why:?}");
            }
        }
        match outbox.offer(vec![0u8; 1]) {
            Err(Overflow::Connection { bytes, frames, .. }) => {
                assert!(
                    bytes < MAX_OUTGOING_BYTES,
                    "the count guard did not fire; the byte ceiling did"
                );
                // The refusal has to say which guard fired, or a flood of tiny
                // frames is diagnosed as "bytes behind" with a byte count far
                // under the ceiling — which reads as a broker miscounting its
                // own bound.
                assert_eq!(
                    frames, MAX_OUTGOING_MESSAGES,
                    "the refusal did not report the count that fired"
                );
            }
            other => panic!("the count guard did not fire: {other:?}"),
        }
    }

    #[test]
    fn descriptor_storage_counts_capacity_until_the_last_recipient() {
        let total = fresh_share();
        let make = |storage: &allocation::Budget, capacity| {
            let mut fds = Vec::with_capacity(capacity);
            fds.push(std::fs::File::open("/dev/null").unwrap().into());
            let charge = DescriptorCharge::take(&total, 1, MAX_OUTGOING_FDS).unwrap();
            Descriptors::new(storage, fds, charge)
        };
        let probe = allocation::Budget::new(usize::MAX).unwrap();
        let single = make(&probe, 1).unwrap();
        let one = probe.used();
        drop(single);
        let storage = allocation::Budget::new(one).unwrap();
        let baseline = storage.used();
        // Identical descriptor count, but a second slot cannot fit.
        assert!(matches!(make(&storage, 2), Err(DescriptorError::NoMemory)));
        assert_eq!(total.load(Ordering::Acquire), 0);
        assert_eq!(storage.used(), baseline);

        let first = make(&storage, 1).unwrap();
        let second = first.try_clone().unwrap();
        drop(first);
        assert_eq!(storage.used(), one);
        assert!(matches!(make(&storage, 1), Err(DescriptorError::NoMemory)));
        assert_eq!(total.load(Ordering::Acquire), 1);
        let mut numbers = [0; MAX_OUTGOING_FDS];
        assert_eq!(second.raw(&mut numbers).len(), 1);
        drop(second);
        assert_eq!(storage.used(), baseline);
        drop(make(&storage, 1).unwrap());
        assert_eq!(total.load(Ordering::Acquire), 0);
        assert_eq!(storage.used(), baseline);
    }

    #[test]
    fn descriptor_owner_must_fit_the_writer_and_release_its_charge() {
        let total = fresh_share();
        let mut numbers = [0; MAX_OUTGOING_FDS];
        for count in [MAX_OUTGOING_FDS + 1, MAX_OUTGOING_FDS, 1] {
            let (mut witness, attached) = pair();
            witness.set_nonblocking(true).unwrap();
            let mut fds = vec![OwnedFd::from(attached)];
            for _ in 1..count {
                fds.push(std::fs::File::open("/dev/null").unwrap().into());
            }
            let charge = DescriptorCharge::take(&total, count, MAX_OUTGOING_FDS + 1).unwrap();
            let expected: Vec<_> = fds.iter().map(AsRawFd::as_raw_fd).collect();
            let result =
                Descriptors::new(&allocation::Budget::new(usize::MAX).unwrap(), fds, charge);
            if count > MAX_OUTGOING_FDS {
                assert!(
                    matches!(result, Err(DescriptorError::InvalidCharge)),
                    "accepted {count} attachments"
                );
            } else {
                let descriptors = result.unwrap();
                let last = descriptors.try_clone().unwrap();
                drop(descriptors);
                assert_eq!(total.load(Ordering::Acquire), count);
                let used = last.raw(&mut numbers);
                assert_eq!(used, expected);
                drop(last);
            }
            assert_eq!(total.load(Ordering::Acquire), 0);
            assert_eq!(std::io::Read::read(&mut witness, &mut [0]).unwrap(), 0);
        }
    }

    /// Tiny frames with descriptor attachments need their own ceiling: byte
    /// and frame counts do not say how many kernel objects a stalled writer
    /// is keeping live for its recipient.
    #[test]
    fn descriptor_attachments_are_bounded_per_recipient() {
        let bus = Bus::new();
        let (_client, server) = pair();
        let outbox = bus.outbox_for(server, fresh_share());
        for which in 0..MAX_OUTGOING_FDS {
            let file = std::fs::File::open("/dev/null").expect("/dev/null");
            let fd: OwnedFd = file.into();
            let total = counter(1);
            let descriptors = Descriptors::new(
                &allocation::Budget::new(usize::MAX).unwrap(),
                vec![fd],
                DescriptorCharge::new(total, 1),
            )
            .expect("one descriptor and one charge");
            if let Err(rejected) = outbox.push_frame(QueuedFrame::carrying(vec![0], descriptors)) {
                panic!("descriptor frame {which} refused: {:?}", rejected.why);
            }
        }
        let file = std::fs::File::open("/dev/null").expect("/dev/null");
        let fd: OwnedFd = file.into();
        let descriptors = Descriptors::new(
            &allocation::Budget::new(usize::MAX).unwrap(),
            vec![fd],
            DescriptorCharge::new(counter(1), 1),
        )
        .expect("one descriptor and one charge");
        match outbox.push_frame(QueuedFrame::carrying(vec![0], descriptors)) {
            Err(Rejected {
                why: Overflow::Connection { bytes, frames, fds },
                ..
            }) => {
                assert_eq!(bytes, MAX_OUTGOING_FDS);
                assert_eq!(frames, MAX_OUTGOING_FDS);
                assert_eq!(fds, MAX_OUTGOING_FDS);
            }
            other => panic!("the descriptor attachment ceiling did not fire: {other:?}"),
        }
    }

    #[test]
    fn refused_growth_returns_the_frame_and_leaves_the_bus_serving() {
        let bus = Bus::new();
        let share = fresh_share();
        let (_client, server) = pair();
        let outbox = bus.outbox_for(server, share.try_clone().unwrap());
        outbox.allow_growth(0);
        let first = outbox.push(vec![0]).unwrap_err();
        assert!(matches!(first.why, Overflow::NoMemory));
        assert_eq!(outbox.frames_pending(), 0);
        assert_eq!(bus.queued_bytes(), 0);
        outbox.allow_growth(1);
        outbox.push_frame(first.frame).unwrap();
        let capacity = outbox.queue.lock().unwrap().frames.capacity();
        for n in 1..capacity {
            outbox
                .push_frame(QueuedFrame::plain(vec![n as u8]))
                .unwrap();
        }
        let received = counter(1);
        let descriptors = Descriptors::new(
            &allocation::Budget::new(usize::MAX).unwrap(),
            vec![std::fs::File::open("/dev/null").unwrap().into()],
            DescriptorCharge::new(received.try_clone().unwrap(), 1),
        )
        .unwrap();
        let mut numbers = [0; MAX_OUTGOING_FDS];
        let raw = descriptors.raw(&mut numbers)[0];
        let frame = QueuedFrame::carrying(vec![42], descriptors);
        let payload = frame.bytes.as_ptr();
        let rejected = outbox.push_frame(frame).unwrap_err();
        assert!(matches!(rejected.why, Overflow::NoMemory));
        assert_eq!(rejected.frame.bytes.as_ptr(), payload);
        assert_eq!(
            rejected
                .frame
                .descriptors
                .as_ref()
                .unwrap()
                .raw(&mut numbers),
            &[raw]
        );
        assert_eq!(received.load(Ordering::Acquire), 1);
        assert_eq!(outbox.frames_pending(), capacity);
        assert_eq!(outbox.pending(), capacity);
        assert_eq!(bus.queued_bytes(), capacity);
        assert_eq!(outbox.pending_descriptors(), 0);
        assert_eq!(share.load(Ordering::Acquire), 0);

        let (_peer, server) = pair();
        let next = bus.outbox_for(server, share.try_clone().unwrap());
        next.push_frame(rejected.frame).unwrap();
        assert_eq!(share.load(Ordering::Acquire), 1);
        let written = next.take().unwrap();
        assert_eq!(written.bytes, [42]);
        drop(written);
        next.finished(1, 1);
        assert_eq!(received.load(Ordering::Acquire), 0);
        assert_eq!(share.load(Ordering::Acquire), 0);
        for n in 0..capacity {
            assert_eq!(outbox.take().unwrap().bytes, [n as u8]);
            outbox.finished(1, 0);
        }
        outbox.push_frame(QueuedFrame::plain(vec![43])).unwrap();
        outbox.close();
        assert_eq!(bus.queued_bytes(), 0);
    }

    /// One frame carrying one descriptor, charged to a bus counter that is
    /// not under test.
    fn one_attachment() -> QueuedFrame {
        let file = std::fs::File::open("/dev/null").expect("/dev/null");
        let fd: OwnedFd = file.into();
        let descriptors = Descriptors::new(
            &allocation::Budget::new(usize::MAX).unwrap(),
            vec![fd],
            DescriptorCharge::new(counter(1), 1),
        )
        .expect("one descriptor and one charge");
        QueuedFrame::carrying(vec![0], descriptors)
    }

    /// The attachment ceiling is also a KEY's, across every connection of
    /// it: two recipients drawing on one share hold one connection's worth
    /// between them, the refusal names the share rather than either queue,
    /// a frame written or dropped gives the share back, and no empty-queue
    /// exception lets a second connection of the key start over.
    #[test]
    fn descriptor_attachments_are_bounded_per_key_across_recipients() {
        let bus = Bus::new();
        let share = fresh_share();
        let (_first_client, first_server) = pair();
        let (_second_client, second_server) = pair();
        let first = bus.outbox_for(first_server, share.try_clone().unwrap());
        let second = bus.outbox_for(second_server, share.try_clone().unwrap());
        for which in 0..MAX_QUEUED_FDS_PER_KEY {
            let outbox = if which % 2 == 0 { &first } else { &second };
            if let Err(rejected) = outbox.push_frame(one_attachment()) {
                panic!("attachment {which} refused: {:?}", rejected.why);
            }
        }
        assert_eq!(share.load(Ordering::Acquire), MAX_QUEUED_FDS_PER_KEY);
        for outbox in [&first, &second] {
            match outbox.push_frame(one_attachment()) {
                Err(Rejected {
                    why: Overflow::Share(held),
                    ..
                }) => assert_eq!(held, MAX_QUEUED_FDS_PER_KEY),
                other => panic!("the key's share did not refuse: {other:?}"),
            }
            assert_eq!(outbox.frames_pending(), MAX_QUEUED_FDS_PER_KEY / 2);
        }
        // A refused frame charged nothing.
        assert_eq!(share.load(Ordering::Acquire), MAX_QUEUED_FDS_PER_KEY);
        // Written from one connection, room for one on the other.
        let written = first.take().expect("a frame to write");
        assert_eq!(share.load(Ordering::Acquire), MAX_QUEUED_FDS_PER_KEY);
        drop(written);
        assert_eq!(share.load(Ordering::Acquire), MAX_QUEUED_FDS_PER_KEY - 1);
        second
            .push_frame(one_attachment())
            .expect("a written attachment made room on the key");
        // Closing one connection gives back everything it was holding.
        second.close();
        assert_eq!(
            share.load(Ordering::Acquire),
            MAX_QUEUED_FDS_PER_KEY / 2 - 1,
            "a closed queue kept its attachments on the key's share"
        );
    }

    /// The COUNT ceiling counts the writer's frame too.
    ///
    /// A draft counted `frames.len()` alone, so taking one frame off the deque
    /// made room for one more than the backstop allows — the byte ceiling had
    /// learned to count the writer's frame and the count ceiling had not.
    #[test]
    fn the_count_ceiling_counts_the_frame_in_the_writers_hands() {
        let bus = Bus::new();
        let (_client, server) = pair();
        let outbox = bus.outbox_for(server, fresh_share());
        for which in 0..MAX_OUTGOING_MESSAGES {
            if let Err(why) = outbox.offer(vec![0u8; 1]) {
                panic!("frame {which} refused: {why:?}");
            }
        }
        // The writer takes one. The deque is one shorter; what the connection
        // is holding is not.
        let taken = outbox.take().expect("a frame to write");
        assert_eq!(taken.bytes.len(), 1);
        assert!(
            matches!(outbox.offer(vec![0u8; 1]), Err(Overflow::Connection { .. })),
            "taking a frame off the deque made room past the count ceiling"
        );
        outbox.finished(1, 0);
        // And once it really is written, there is room again.
        assert!(outbox.offer(vec![0u8; 1]).is_ok());
    }

    /// The bus's own ceiling, which no single connection's reaches.
    #[test]
    fn the_bus_bounds_what_every_connection_holds_together() {
        let bus = Bus::new();
        let mut held = Vec::new();
        let mut boxes = Vec::new();
        for _ in 0..8 {
            let (client, server) = pair();
            held.push(client);
            boxes.push(bus.outbox_for(server, fresh_share()));
        }
        // Each takes one whole message, which its OWN ceiling allows. The
        // bus's does not, and it is the bus's that has to bind.
        let mut refused = 0;
        for outbox in &boxes {
            match outbox.offer(vec![0u8; MAX_OUTGOING_BYTES]) {
                Ok(()) => {}
                Err(Overflow::Bus(_)) => {
                    assert_eq!(outbox.frames_pending(), 0);
                    refused += 1;
                }
                other => panic!("refused for the wrong reason: {other:?}"),
            }
        }
        assert!(refused > 0, "the bus ceiling never fired");
        assert!(
            bus.queued_bytes() <= MAX_OUTGOING_BYTES_TOTAL,
            "the bus went past its ceiling: {} > {MAX_OUTGOING_BYTES_TOTAL}",
            bus.queued_bytes()
        );

        // NOT the remedy working — the remedy declining to act. Nothing here
        // has said Hello, so the directory is empty and there is no addressable
        // consumer to relieve. A draft headed this "the largest consumer goes,
        // and its bytes come back", which is the opposite of what the two
        // assertions below check, and would have let a reader credit this test
        // with coverage it does not have.
        let before = bus.queued_bytes();
        let relieved = bus.relieve_largest();
        assert!(
            relieved.is_none(),
            "nothing has said Hello, so nothing is addressable to relieve"
        );
        assert_eq!(bus.queued_bytes(), before, "an unnamed peer was relieved");
    }

    /// applications/bus.md's remedy when the BUS ceiling is reached: the largest consumer goes,
    /// rather than everyone being refused. The test above proves the ceiling
    /// binds; this one proves the remedy picks the right connection and gives
    /// its bytes back, which is what makes the bus usable again afterwards.
    #[test]
    fn the_bus_relieves_whoever_is_holding_the_most() {
        let bus = Bus::new();
        let mut kept = Vec::new();
        let mut boxes = Vec::new();
        let mut names = Vec::new();
        for which in 0..3usize {
            let (client, server) = pair();
            kept.push(client);
            let outbox = bus.outbox_for(server, fresh_share());
            let name = bus.join(&outbox, 1000, 5000 + which as i32).expect("join");
            names.push(name);
            boxes.push(outbox);
        }

        // The middle one holds twice what its neighbours do.
        let small = MAX_OUTGOING_BYTES / 8;
        for (which, outbox) in boxes.iter().enumerate() {
            let size = if which == 1 { small * 2 } else { small };
            outbox.offer(vec![0u8; size]).expect("push");
        }

        let before = bus.queued_bytes();
        let relieved = bus.relieve_largest().expect("somebody was relieved");
        assert_eq!(
            relieved.as_str(),
            names.get(1).map(String::as_str),
            "the wrong connection was relieved"
        );
        assert!(
            bus.queued_bytes() < before,
            "relieving a connection did not give its bytes back: {} vs {before}",
            bus.queued_bytes()
        );
        // The relieved connection is closed, so nothing more is queued to it.
        let closed = boxes.get(1).expect("three outboxes");
        assert_eq!(closed.offer(vec![0u8; 8]), Err(Overflow::Closed));
        // Its neighbours are untouched and still take messages.
        let neighbour = boxes.first().expect("three outboxes");
        assert_eq!(neighbour.offer(vec![0u8; 8]), Ok(()));
    }

    /// A frame the writer is blocked on is STILL this connection's memory.
    ///
    /// The bound is on memory, not on a deque. A draft uncharged the frame in
    /// `take`, before the write, so a writer stuck against a peer that had
    /// stopped reading held a whole 16 MiB message that no counter knew about
    /// — and the queue it came from now looked empty, so the per-connection
    /// exception admitted another. That is the bus multiplier rebuilt one
    /// frame lower down, and no test could see it because the tests that
    /// measured the ceilings never started a writer.
    #[test]
    fn a_frame_in_the_writers_hands_is_still_this_connections_memory() {
        use std::io::Write;

        let bus = Bus::new();
        let (client, server) = pair();
        let outbox = bus.outbox_for(server, fresh_share());
        let writing = outbox.try_clone().unwrap();
        let writer = std::thread::spawn(move || {
            while let Some(frame) = writing.take() {
                let size = frame.bytes.len();
                let mut stream = writing.stream();
                let outcome = stream.write_all(&frame.bytes);
                drop(frame);
                writing.finished(size, 0);
                if outcome.is_err() {
                    return;
                }
            }
        });

        outbox.push(vec![0u8; MAX_OUTGOING_BYTES]).expect("push");
        // The client never reads, so the socket buffer fills and the writer
        // blocks part-way through the frame — with the frame in its hands.
        let deadline = Instant::now() + Duration::from_secs(20);
        while outbox.in_flight() == 0 {
            assert!(Instant::now() < deadline, "the writer never took the frame");
            std::thread::yield_now();
        }
        assert_eq!(outbox.queued(), 0, "the deque should be empty by now");
        assert_eq!(
            outbox.pending(),
            MAX_OUTGOING_BYTES,
            "an in-flight frame vanished from this connection's account"
        );
        assert_eq!(
            bus.queued_bytes(),
            MAX_OUTGOING_BYTES,
            "an in-flight frame vanished from the bus's account"
        );
        // So a second maximum message does NOT fit: the connection is holding
        // one already, whoever happens to be holding it.
        assert!(
            matches!(
                outbox.offer(vec![0u8; MAX_OUTGOING_BYTES]),
                Err(Overflow::Connection { .. })
            ),
            "an emptied deque let a second maximum message in"
        );

        drop(client);
        outbox.close();
        let _ = writer.join();
        assert_eq!(
            bus.queued_bytes(),
            0,
            "closing did not give the in-flight bytes back"
        );
    }

    /// An in-flight frame is given back ONCE.
    ///
    /// Both `close` and the writer's `finished` reclaim, and they can both
    /// fire for the same frame: `close` shuts the socket down, which is what
    /// releases the writer to call `finished`. If neither guards against the
    /// other the bus's count walks DOWN past what is really held — the
    /// direction that silently removes the ceiling rather than tightening it,
    /// and the one a `saturating_sub` floor at zero hides completely unless
    /// somebody else is holding bytes at the time.
    #[test]
    fn an_in_flight_frame_is_given_back_once() {
        use std::io::Write;

        let bus = Bus::new();
        // A bystander holding a frame, so the count has somewhere to fall to
        // that is not zero.
        let (_watching, watched) = pair();
        let bystander = bus.outbox_for(watched, fresh_share());
        bystander
            .push(vec![0u8; MAX_OUTGOING_BYTES])
            .expect("the bystander's frame");

        let (client, server) = pair();
        let outbox = bus.outbox_for(server, fresh_share());
        let writing = outbox.try_clone().unwrap();
        let writer = std::thread::spawn(move || {
            while let Some(frame) = writing.take() {
                let size = frame.bytes.len();
                let mut stream = writing.stream();
                let outcome = stream.write_all(&frame.bytes);
                drop(frame);
                writing.finished(size, 0);
                if outcome.is_err() {
                    return;
                }
            }
        });
        outbox.push(vec![0u8; MAX_OUTGOING_BYTES]).expect("push");
        let deadline = Instant::now() + Duration::from_secs(20);
        while outbox.in_flight() == 0 {
            assert!(Instant::now() < deadline, "the writer never took the frame");
            std::thread::yield_now();
        }
        assert_eq!(bus.queued_bytes(), MAX_OUTGOING_BYTES * 2);

        // Closing reclaims the in-flight frame AND releases the writer, which
        // then reports the same frame finished.
        outbox.close();
        drop(client);
        let _ = writer.join();
        assert_eq!(
            bus.queued_bytes(),
            MAX_OUTGOING_BYTES,
            "one frame was given back twice; the bystander's bytes vanished with it"
        );
    }

    /// `close` releases the SOCKET, not the ALLOCATION.
    ///
    /// A draft had `close` reclaim the in-flight bytes itself. That is earlier
    /// than the writer lets go: `close` shuts the socket down, and the blocked
    /// `sendmsg` still has to return before the `Vec` is freed. Budget freed
    /// in that window is real budget against memory that is still live, so a
    /// caller retrying straight after a relief could admit a second maximum
    /// message beside the first. Only the writer knows when the bytes are
    /// gone, so only the writer gives them back.
    ///
    /// No writer thread here: `take` stands in for one, which is what makes
    /// the window observable at all rather than a microsecond wide.
    #[test]
    fn closing_does_not_free_bytes_the_writer_still_holds() {
        let bus = Bus::new();
        let (_client, server) = pair();
        let outbox = bus.outbox_for(server, fresh_share());
        outbox.push(vec![0u8; 4096]).expect("push");

        let frame = outbox.take().expect("a frame to write");
        assert_eq!(bus.queued_bytes(), 4096);

        outbox.close();
        assert_eq!(
            bus.queued_bytes(),
            4096,
            "close freed budget against memory that is still live"
        );

        drop(frame);
        outbox.finished(4096, 0);
        assert_eq!(bus.queued_bytes(), 0, "the writer's release did not land");
    }

    /// Nobody is relieved when nobody is holding anything. The remedy names a
    /// victim and the caller retries on the strength of it, so "the largest
    /// consumer" has to be a consumer.
    #[test]
    fn nothing_is_relieved_when_nothing_is_held() {
        let bus = Bus::new();
        let mut kept = Vec::new();
        for which in 0..3usize {
            let (client, server) = pair();
            kept.push(client);
            let outbox = bus.outbox_for(server, fresh_share());
            bus.join(&outbox, 1000, 9300 + which as i32).expect("join");
        }
        assert_eq!(bus.queued_bytes(), 0);
        assert!(
            bus.relieve_largest().is_none(),
            "a connection holding nothing was disconnected as the largest consumer"
        );
    }

    /// The remedy frees a frame the WRITER is holding, and does it in time
    /// for the retry that follows.
    ///
    /// `close` reclaims the in-flight bytes itself rather than waiting for the
    /// blocked writer to come back from `sendmsg` and hand them over. Without
    /// that, `relieve_largest` returns before the budget has moved and the
    /// broker's one retry fails against a bus it has just made room in — the
    /// remedy would report success and change nothing.
    #[test]
    fn the_remedy_frees_a_frame_the_writer_is_holding() {
        use std::io::Write;

        let bus = Bus::new();
        let mut kept = Vec::new();
        let mut writers = Vec::new();
        for which in 0..4usize {
            let (client, server) = pair();
            kept.push(client);
            let outbox = bus.outbox_for(server, fresh_share());
            bus.join(&outbox, 1000, 9200 + which as i32).expect("join");
            outbox.push(vec![0u8; MAX_OUTGOING_BYTES]).expect("push");
            let writing = outbox.try_clone().unwrap();
            writers.push(std::thread::spawn(move || {
                while let Some(frame) = writing.take() {
                    let size = frame.bytes.len();
                    let mut stream = writing.stream();
                    let outcome = stream.write_all(&frame.bytes);
                    drop(frame);
                    writing.finished(size, 0);
                    if outcome.is_err() {
                        return;
                    }
                }
            }));
            // Nobody reads, so the frame ends up in the writer's hands.
            let deadline = Instant::now() + Duration::from_secs(20);
            while outbox.in_flight() == 0 {
                assert!(Instant::now() < deadline, "the writer never took the frame");
                std::thread::yield_now();
            }
        }
        assert_eq!(bus.queued_bytes(), MAX_OUTGOING_BYTES_TOTAL);

        let (client, server) = pair();
        kept.push(client);
        let latecomer = bus.outbox_for(server, fresh_share());
        assert!(matches!(
            latecomer.offer(vec![0u8; 8]),
            Err(Overflow::Bus(_))
        ));
        assert!(bus.relieve_largest().is_some(), "nobody was relieved");
        assert!(
            latecomer.offer(vec![0u8; 8]).is_ok(),
            "the remedy did not free the frame its victim was writing"
        );

        latecomer.close();
        drop(kept);
        for writer in writers {
            let _ = writer.join();
        }
    }

    /// Relieving the largest consumer MAKES ROOM. That is what turns applications/bus.md's
    /// remedy from a diagnosis into a remedy: the broker retries the append it
    /// just failed, rather than reporting the ceiling to whoever asked.
    #[test]
    fn relieving_the_largest_consumer_makes_room() {
        let bus = Bus::new();
        let mut kept = Vec::new();
        let mut boxes = Vec::new();
        for which in 0..4usize {
            let (client, server) = pair();
            kept.push(client);
            let outbox = bus.outbox_for(server, fresh_share());
            bus.join(&outbox, 1000, 9000 + which as i32).expect("join");
            outbox.push(vec![0u8; MAX_OUTGOING_BYTES]).expect("push");
            boxes.push(outbox);
        }
        assert_eq!(bus.queued_bytes(), MAX_OUTGOING_BYTES_TOTAL);

        // One more byte does not fit anywhere.
        let (client, server) = pair();
        kept.push(client);
        let latecomer = bus.outbox_for(server, fresh_share());
        assert!(matches!(
            latecomer.offer(vec![0u8; 8]),
            Err(Overflow::Bus(_))
        ));

        assert!(bus.relieve_largest().is_some(), "nobody was relieved");
        assert!(
            latecomer.offer(vec![0u8; 8]).is_ok(),
            "the remedy freed nothing"
        );
    }

    /// Closing gives back what was queued. Without it the bus's count only
    /// rises, and a broker that has served enough connections believes it is
    /// full of messages nobody is waiting for.
    #[test]
    fn closing_a_connection_returns_its_queue_to_the_bus() {
        let bus = Bus::new();
        let (_client, server) = pair();
        let outbox = bus.outbox_for(server, fresh_share());
        outbox.offer(vec![0u8; 4096]).expect("push");
        assert_eq!(bus.queued_bytes(), 4096);
        outbox.close();
        assert_eq!(bus.queued_bytes(), 0, "the queue was not given back");
        assert_eq!(
            outbox.offer(vec![0u8; 1]),
            Err(Overflow::Closed),
            "a closed outbox accepted a frame"
        );
    }

    /// The writer thread is what makes this a queue rather than a blocking
    /// write: what goes in comes out of the socket, in order, and the thread
    /// ends when the outbox closes.
    ///
    /// The thread here writes with `std`, where the transport's writes with
    /// `sendmsg`. That is the point of the split: this file's job is that the
    /// frames come out in the order they went in, and it can prove that
    /// without going anywhere near the rostered syscall surface.
    #[test]
    fn what_is_queued_reaches_the_socket_in_order() {
        use std::io::{Read, Write};

        let bus = Bus::new();
        let (mut client, server) = pair();
        let outbox = bus.outbox_for(server, fresh_share());
        let writing = outbox.try_clone().unwrap();
        let writer = std::thread::spawn(move || {
            while let Some(frame) = writing.take() {
                let mut stream = writing.stream();
                if stream.write_all(&frame.bytes).is_err() {
                    return;
                }
            }
        });

        for which in 0u8..8 {
            outbox.offer(vec![which; 4]).expect("push");
        }
        let mut got = [0u8; 32];
        let mut have = 0;
        while have < got.len() {
            match client.read(&mut got[have..]) {
                Ok(0) => break,
                Ok(read) => have += read,
                Err(error) => panic!("read: {error}"),
            }
        }
        assert_eq!(have, 32, "not everything queued was written");
        for which in 0u8..8 {
            let at = usize::from(which) * 4;
            assert_eq!(
                got.get(at..at + 4),
                Some([which; 4].as_slice()),
                "frame {which} arrived out of order or altered"
            );
        }
        outbox.close();
        writer.join().expect("the writer thread did not end");
    }
}
