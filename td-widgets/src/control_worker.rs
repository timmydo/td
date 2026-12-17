//! Consumer-side scheduling for the bounded control worker.
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use td_alloc::{Budget, BudgetShared, Reservations};
use td_encoding::control::{
    worker::{Attempt, Connections, Response, Session, CONNECTIONS, IO_BYTES},
    OwnedFrame, Parse, Result,
};
use td_std::string::String;

pub const DEADLINE: Duration = Duration::from_secs(5);

/// The acceptor supplies a checked absolute deadline. Neither request
/// progress nor a later poll can move it or reopen a closed connection.
#[derive(Debug)]
pub struct Live<D> {
    active: AtomicBool,
    deadline: D,
}

impl<D: Ord> Live<D> {
    pub fn new(deadline: D) -> Self {
        Self {
            active: AtomicBool::new(true),
            deadline,
        }
    }

    pub fn at(&self, now: D) -> bool {
        self.active.load(Ordering::Relaxed) && now < self.deadline
    }

    pub fn cancel(&self) {
        self.active.store(false, Ordering::Relaxed);
    }
}

pub fn poll_interval(idle: bool) -> Duration {
    if idle {
        Duration::from_millis(100)
    } else {
        Duration::from_millis(10)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn {
    Service,
    /// Only attempt pending output. Never accept, read or dispatch.
    Shutdown,
}

pub trait Transport<W> {
    fn read(&self, bytes: &mut [u8]) -> Attempt;
    fn poll(&self, response: &mut W) -> Response;
    fn write(&self, head: &[u8], body: &[u8]) -> Attempt;
}

/// One framed exchange. A queued job can retain its share of the token
/// after disconnect but cannot revive it or extend the deadline.
pub struct Conversation<D: Ord, W> {
    live: BudgetShared<Live<D>>,
    session: Session<W>,
}

impl<D: Ord, W> Conversation<D, W> {
    pub fn accept_in(budget: &Budget, deadline: D) -> Option<Self> {
        Some(Self {
            live: BudgetShared::new(budget, Live::new(deadline)).ok()?,
            session: Session::default(),
        })
    }
    pub fn cancel(&self) {
        self.live.cancel();
    }
    pub fn step<R: Parse>(
        &mut self,
        turn: Turn,
        now: D,
        scratch: &mut [u8; IO_BYTES],
        io: &impl Transport<W>,
        provide: impl FnOnce(usize) -> Option<td_std::vec::Vec<u8>>,
        submit: impl FnOnce(R, BudgetShared<Live<D>>) -> Option<W>,
    ) -> bool {
        if !self.live.at(now) {
            return false;
        }
        self.session.step(
            scratch,
            |bytes| match turn {
                Turn::Service => io.read(bytes),
                Turn::Shutdown => Attempt::Failed,
            },
            provide,
            |request| submit(request, self.live.try_clone().ok()?),
            |reply| io.poll(reply),
            |head, body| io.write(head, body),
        )
    }
}

impl<D: Ord, W> Drop for Conversation<D, W> {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Advance every admitted client once per turn. Drop all remaining
/// connections before returning, including on a fatal listener error.
pub fn drive<C, E>(
    stop: &AtomicBool,
    scratch: &mut [u8; IO_BYTES],
    mut accept: impl FnMut() -> core::result::Result<Option<C>, E>,
    mut step: impl FnMut(&mut C, &mut [u8; IO_BYTES], Turn) -> bool,
    mut park: impl FnMut(Duration),
) -> core::result::Result<(), E> {
    let mut connections = Connections::default();
    while !stop.load(Ordering::Acquire) {
        connections.turn(&mut accept, |client| step(client, scratch, Turn::Service))?;
        park(poll_interval(connections.is_empty()));
    }
    // The reply that closed the window may have woken us for the last time.
    connections.turn(
        || Ok(None),
        |client| {
            step(client, scratch, Turn::Shutdown);
            false
        },
    )
}

/// Expired jobs never consume storage, even for invalid payloads.
pub fn respond_copy_in(
    admission: &dyn Reservations,
    live: bool,
    payload: &[u8],
    queue: impl FnOnce(OwnedFrame) -> bool,
) -> Result<bool> {
    if !live {
        return Ok(false);
    }
    Ok(queue(OwnedFrame::copy_in(admission, payload)?))
}

/// Discard at most one queue's worth of expired jobs per poll. Never
/// inspect the next item once this turn's receive allowance is gone.
pub fn next_live<J, E>(
    mut receive: impl FnMut() -> core::result::Result<Option<J>, E>,
    mut live: impl FnMut(&J) -> bool,
) -> core::result::Result<Option<J>, E> {
    for _ in 0..CONNECTIONS {
        let Some(job) = receive()? else { break };
        if live(&job) {
            return Ok(Some(job));
        }
    }
    Ok(None)
}

/// A consumer may apply a change while its client disconnects. Recheck
/// after dispatch before retaining or validating the reply.
pub fn respond_in(
    admission: &dyn Reservations,
    mut live: impl FnMut() -> bool,
    dispatch: impl FnOnce() -> String,
    queue: impl FnOnce(OwnedFrame) -> bool,
) -> Result<bool> {
    if !live() {
        return Ok(false);
    }
    let payload = dispatch();
    if !live() {
        return Ok(false);
    }
    Ok(queue(OwnedFrame::take_in(admission, payload.into_bytes())?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_alloc::Alloc;
    use td_encoding::control::{Error, MAX_FRAME};
    use td_std::vec::Vec;

    #[test]
    fn admission_retains_order_and_parks_after_servicing_clients() {
        let stop = AtomicBool::new(false);
        let mut incoming = [Some(1), Some(2), None, Some(3), None].into_iter();
        let mut seen = Vec::new();
        let mut waits = Vec::new();
        let result = drive(
            &stop,
            &mut [0; IO_BYTES],
            || Ok::<_, ()>(incoming.next().flatten()),
            |client, scratch, turn| {
                assert_eq!(turn, Turn::Service);
                seen.push(*client);
                let old = scratch[0];
                scratch[0] = *client;
                *client == 2 && old == 1
            },
            |wait| {
                waits.push(wait);
                if waits.len() == 2 {
                    stop.store(true, Ordering::Relaxed);
                }
            },
        );
        assert_eq!(result, Ok(()));
        assert_eq!(seen, [1, 2, 2, 3]);
        assert_eq!(waits, [poll_interval(false), poll_interval(true)]);
    }

    #[test]
    fn shutdown_steps_survivors_once_and_never_accepts_or_parks_again() {
        let stop = AtomicBool::new(false);
        let mut accepted = 0;
        let mut steps = Vec::new();
        let result = drive(
            &stop,
            &mut [0; IO_BYTES],
            || {
                assert!(!stop.load(Ordering::Relaxed));
                accepted += 1;
                Ok::<_, ()>(Some(accepted))
            },
            |client, _, turn| {
                if turn == Turn::Shutdown {
                    steps.push(*client);
                }
                *client % 2 == 0
            },
            |_| assert!(!stop.swap(true, Ordering::Release)),
        );
        assert_eq!(result, Ok(()));
        assert_eq!(accepted, CONNECTIONS);
        assert_eq!(steps, [2, 4, 6, 8]);
    }

    #[test]
    #[allow(clippy::panic)]
    fn fatal_accept_drops_waiting_clients_before_return() {
        let stop = AtomicBool::new(false);
        let live = Live::new(42);
        struct Client<'a>(&'a Live<i32>);
        impl Drop for Client<'_> {
            fn drop(&mut self) {
                self.0.cancel();
            }
        }
        let mut first = Some(Client(&live));
        let result = drive(
            &stop,
            &mut [0; IO_BYTES],
            || first.take().map(Some).ok_or("fatal"),
            |_, _, _| panic!(),
            |_| panic!(),
        );
        assert_eq!(result, Err("fatal"));
        assert!(!live.at(0));
    }

    #[test]
    #[allow(clippy::panic)]
    fn borrowed_replies_admit_before_queueing() {
        assert_eq!(
            respond_copy_in(&Alloc::new(0), false, b"", |_| panic!()),
            Ok(false)
        );
        assert_eq!(
            respond_copy_in(&Alloc::new(0), true, b"", |_| panic!()),
            Err(Error::Protocol)
        );
        let send = |policy: &dyn Reservations| {
            respond_copy_in(policy, true, b"ok", |f| f.payload() == b"ok")
        };
        assert_eq!(send(&Alloc::new(0)), Err(Error::Limit));
        assert_eq!(send(&Alloc::new(1)), Ok(true));
        let unrestricted = Alloc::UNLIMITED;
        assert_eq!(send(&unrestricted), Ok(true));
    }

    #[test]
    fn cancellation_and_the_absolute_deadline_both_stop_dispatch() {
        let live = Live::new(DEADLINE);
        assert!(live.at(Duration::ZERO));
        assert!(live.at(DEADLINE - Duration::from_nanos(1)));
        assert!(!live.at(DEADLINE));
        assert!(!live.at(Duration::MAX));
        let early = Live::new(5);
        assert!(early.at(1));
        early.cancel();
        assert!(!early.at(1));
        assert!(!early.at(4));
        assert_eq!(poll_interval(false), Duration::from_millis(10));
        assert_eq!(poll_interval(true), Duration::from_millis(100));
    }

    #[test]
    fn poll_stops_before_the_next_arrival_or_disconnect() {
        let mut expired = 0;
        let mut receive = || {
            expired += 1;
            if expired <= CONNECTIONS {
                Ok(Some(0))
            } else {
                Err("stopped")
            }
        };
        assert_eq!(next_live(&mut receive, |_| false), Ok(None));
        assert_eq!(next_live(receive, |_| false), Err("stopped"));
        let mut arrivals = [Some(0), Some(1), None, Some(2)].into_iter();
        let mut poll = || next_live(|| Ok::<_, ()>(arrivals.next().flatten()), |&job| job != 0);
        assert_eq!(poll(), Ok(Some(1)));
        assert_eq!(poll(), Ok(None));
        assert_eq!(poll(), Ok(Some(2)));
    }

    #[test]
    fn expired_dispatch_never_queues_or_validates_a_reply() {
        let mut called = 0;
        let mut queued = 0;
        for first in [false, true] {
            let mut checks = [first, false].into_iter();
            assert_eq!(
                respond_in(
                    &Alloc::new(0),
                    || checks.next().unwrap_or(false),
                    || {
                        called += 1;
                        String::new()
                    },
                    |_| {
                        queued += 1;
                        true
                    }
                ),
                Ok(false)
            );
        }
        assert_eq!((called, queued), (1, 0));
    }

    #[test]
    fn reply_admission_precedes_queueing() {
        let mut queued = 0;
        let mut queue = |frame: OwnedFrame| {
            queued += 1;
            assert_eq!(frame.payload(), b"ok");
            false
        };
        let large = || {
            let mut text = String::with_capacity(MAX_FRAME + 1);
            text.push_str("ok");
            text
        };
        assert_eq!(
            respond_in(&Alloc::new(0), || true, large, &mut queue),
            Err(Error::Limit)
        );
        assert_eq!(
            respond_in(&Alloc::new(0), || true, || "ok".into(), queue),
            Ok(false)
        );
        assert_eq!(queued, 1);
    }
}
