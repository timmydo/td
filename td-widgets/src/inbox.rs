//! Wayland stream framing and received rights. An event and its right
//! may arrive on different reads, so the consumer drains each in order.

use crate::wire::{self, Message};
use core::time::Duration;
use td_alloc::Reservations;
use td_std::{string::String, vec::Vec};

pub const READ_BYTES: usize = 16 * 1024;
pub const PENDING_BYTES: usize = 128 * 1024;
pub const DESCRIPTORS: usize = 8;

pub const IDLE_WAIT: Duration = Duration::from_millis(100);

/// Scheduling shared by turn startup, reads and writes. The host
/// measures time left to an absolute deadline.
pub struct Schedule<D> {
    pub deadline: Option<D>,
    pub wait: Duration,
}

impl<D> Default for Schedule<D> {
    fn default() -> Self {
        Self {
            deadline: None,
            wait: IDLE_WAIT,
        }
    }
}

impl<D: Copy> Schedule<D> {
    pub fn budget_in(
        &self,
        admission: &dyn Reservations,
        limit: Duration,
        remaining: impl FnOnce(D) -> Option<Duration>,
    ) -> Result<Duration, String> {
        budget(self.deadline, limit, remaining)
            .map_err(|why| td_alloc::string_in(admission, why).unwrap_or_default())
    }

    /// Reset the per-turn idle wait only after checking startup expiry.
    pub fn begin_in(
        &mut self,
        admission: &dyn Reservations,
        limit: Duration,
        idle: Duration,
        remaining: impl FnOnce(D) -> Option<Duration>,
    ) -> Result<(), String> {
        self.budget_in(admission, limit, remaining)?;
        self.wait = idle;
        Ok(())
    }

    /// No waker means a direct receive. A wake without stream readiness
    /// ends this turn before the host installs a socket timeout.
    pub fn read_in<W>(
        &self,
        admission: &dyn Reservations,
        remaining: impl FnOnce(D) -> Option<Duration>,
        waker: Option<W>,
        poll: impl FnOnce(W, Duration) -> Result<Option<Duration>, String>,
    ) -> Result<Option<ReadWait>, String> {
        let wait = self.budget_in(admission, self.wait, remaining)?;
        match waker {
            None => Ok(Some(ReadWait::Direct(wait))),
            Some(waker) => Ok(poll(waker, wait)?.map(ReadWait::Polled)),
        }
    }
}

/// A zero scheduling interval is valid, but an expired startup deadline
/// must stop even a zero-wait turn.
pub fn budget<D>(
    deadline: Option<D>,
    limit: Duration,
    remaining: impl FnOnce(D) -> Option<Duration>,
) -> Result<Duration, &'static str> {
    let Some(deadline) = deadline else {
        return Ok(limit);
    };
    remaining(deadline)
        .filter(|d| !d.is_zero())
        .map(|d| d.min(limit))
        .ok_or("Wayland initial commit deadline")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadWait {
    Direct(Duration),
    Polled(Duration),
}

impl ReadWait {
    /// The kernel socket timeout must be positive, including a direct
    /// receive when the application asks for zero idle time.
    pub fn timeout(self) -> Duration {
        match self {
            Self::Direct(wait) | Self::Polled(wait) => wait.max(Duration::from_nanos(1)),
        }
    }

    /// An inherited nonblocking socket may return immediately. A poll
    /// already waited for readiness, so it never incurs a second delay.
    pub fn backoff(self, elapsed: impl FnOnce() -> Duration) -> Option<Duration> {
        let Self::Direct(wait) = self else {
            return None;
        };
        wait.checked_sub(elapsed()).filter(|left| !left.is_zero())
    }
}

/// Poll both endpoints once. A wake costs at most 64 drain attempts,
/// including interruptions. A queued wake beyond that ends the next wait.
pub fn wait_for_stream<E>(
    wait: Duration,
    poll: impl FnOnce(u16) -> Result<[bool; 2], E>,
    mut drain: impl FnMut() -> Result<bool, E>,
    elapsed: impl FnOnce() -> Duration,
) -> Result<Option<Duration>, E> {
    let partial = u128::from(!wait.subsec_nanos().is_multiple_of(1_000_000));
    let millis = u16::try_from(wait.as_millis().saturating_add(partial)).unwrap_or(u16::MAX);
    let [stream, woken] = poll(millis)?;
    if woken {
        for _ in 0..64 {
            if !drain()? {
                break;
            }
        }
    }
    // A socket timeout cannot be zero, even on a zero-wait probe.
    Ok(stream.then(|| wait.saturating_sub(elapsed()).max(Duration::from_millis(1))))
}

#[derive(Debug, Eq, PartialEq)]
pub enum Error {
    Length,
    Budget,
    Storage,
}

impl Error {
    pub fn message_in(self, admission: &dyn Reservations, source: &str) -> String {
        let what = match self {
            Self::Storage => return String::new(),
            Self::Budget => "budget",
            Self::Length => "length",
        };
        td_alloc::format_in(admission, format_args!("{source} receive {what}")).unwrap_or_default()
    }
}

/// Outcome of one live receive. A timeout or interruption ends the wait.
pub enum Read<R> {
    Received(usize, Vec<R>),
    Quiet,
    WouldBlock,
}

pub struct Inbox<R> {
    pending: Vec<u8>,
    rights: [Option<R>; DESCRIPTORS],
}

impl<R> Default for Inbox<R> {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            rights: core::array::from_fn(|_| None),
        }
    }
}

impl<R> Inbox<R> {
    /// Admit the entire byte budget up front for a long-running connection.
    pub fn new_in(admission: &dyn Reservations) -> Result<Self, Error> {
        Ok(Self {
            pending: td_alloc::with_capacity_in(admission, PENDING_BYTES)
                .map_err(|_| Error::Storage)?,
            ..Self::default()
        })
    }

    pub fn descriptors(&self) -> usize {
        self.rights.iter().take_while(|slot| slot.is_some()).count()
    }

    pub fn has_bytes(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Apply one live read and return any remaining delay to the host.
    /// Unlike a scripted batch, the live connection cannot end at EOF.
    pub fn live_in(
        &mut self,
        admission: &dyn Reservations,
        buffer: &[u8],
        read: Read<R>,
        wait: ReadWait,
        elapsed: impl FnOnce() -> Duration,
    ) -> Result<Option<Duration>, String> {
        match read {
            Read::WouldBlock => return Ok(wait.backoff(elapsed)),
            Read::Quiet => {}
            Read::Received(count, rights) => {
                if !self
                    .accept_in(admission, buffer, (count, rights))
                    .map_err(|e| e.message_in(admission, "Wayland"))?
                {
                    return Err(
                        td_alloc::string_in(admission, "Wayland compositor disconnected")
                            .unwrap_or_default(),
                    );
                }
            }
        }
        Ok(None)
    }

    /// Validate the count before publishing any bytes or rights. EOF
    /// transfers no owners, even if the transport supplied rights.
    pub fn accept_in(
        &mut self,
        admission: &dyn Reservations,
        buffer: &[u8],
        (count, rights): (usize, Vec<R>),
    ) -> Result<bool, Error> {
        if count == 0 {
            return Ok(false);
        }
        let bytes = buffer.get(..count).ok_or(Error::Length)?;
        self.receive_in(admission, bytes, rights)?;
        Ok(true)
    }

    /// A refused read drops only the new rights and queues no bytes.
    pub fn receive_in(
        &mut self,
        admission: &dyn Reservations,
        bytes: &[u8],
        rights: Vec<R>,
    ) -> Result<(), Error> {
        let start = self.descriptors();
        if bytes.len() > READ_BYTES
            || bytes.len() > PENDING_BYTES.saturating_sub(self.pending.len())
            || rights.len() > DESCRIPTORS.saturating_sub(start)
        {
            return Err(Error::Budget);
        }
        let slots = self.rights.get_mut(start..).ok_or(Error::Budget)?;
        td_alloc::extend_from_slice_in(admission, &mut self.pending, bytes)
            .map_err(|_| Error::Storage)?;
        for (slot, right) in slots.iter_mut().zip(rights) {
            *slot = Some(right);
        }
        Ok(())
    }

    /// Enqueue a single right delivered separately from its event.
    pub fn push(&mut self, right: R) -> Result<(), Error> {
        let slot = self
            .rights
            .iter_mut()
            .find(|slot| slot.is_none())
            .ok_or(Error::Budget)?;
        *slot = Some(right);
        Ok(())
    }

    pub fn pop(&mut self) -> Option<R> {
        let right = self.rights.first_mut()?.take()?;
        self.rights.rotate_left(1);
        Some(right)
    }

    /// Receive a whole scripted batch. Quiet and EOF both end the batch,
    /// while any failure drops all rights without handing a prefix back.
    pub fn drain_in<T>(
        admission: &dyn Reservations,
        mut receive: impl FnMut(&mut [u8; READ_BYTES]) -> Result<Option<(usize, Vec<R>)>, String>,
        convert: impl FnMut(R) -> T,
    ) -> Result<(Vec<Message>, Vec<T>), String> {
        let mut inbox = Self::default();
        let mut buffer = [0; READ_BYTES];
        while let Some(read) = receive(&mut buffer)? {
            if !inbox
                .accept_in(admission, &buffer, read)
                .map_err(|e| e.message_in(admission, "peer"))?
            {
                break;
            }
        }
        inbox.finish_in(admission, convert)
    }

    /// Consume a scripted peer's entire batch. Publish neither messages
    /// nor rights if the last request is incomplete or storage is refused.
    pub fn finish_in<T>(
        mut self,
        admission: &dyn Reservations,
        mut convert: impl FnMut(R) -> T,
    ) -> Result<(Vec<Message>, Vec<T>), String> {
        let mut messages = Vec::new();
        while let Some(message) = self.take_in(admission)? {
            td_alloc::push_in(admission, &mut messages, message).map_err(|_| String::new())?;
        }
        if self.has_bytes() {
            return Err(
                td_alloc::string_in(admission, "peer received a partial request")
                    .unwrap_or_default(),
            );
        }
        let mut rights =
            td_alloc::with_capacity_in(admission, self.descriptors()).map_err(|_| String::new())?;
        while let Some(right) = self.pop() {
            td_alloc::push_in(admission, &mut rights, convert(right)).map_err(|_| String::new())?;
        }
        Ok((messages, rights))
    }

    pub fn take_in(&mut self, admission: &dyn Reservations) -> Result<Option<Message>, String> {
        wire::take_in(admission, &mut self.pending)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    #[test]
    fn live_read_only_delays_a_blocked_direct_receive() {
        let all = Alloc::UNLIMITED;
        let mut inbox = Inbox::default();
        let wait = Duration::from_millis(8);
        let direct = ReadWait::Direct(wait);
        let clocks = core::cell::Cell::new(0);
        let unused = || {
            clocks.set(clocks.get() + 1);
            Duration::ZERO
        };
        assert_eq!(
            inbox.live_in(&all, &[], Read::Quiet, direct, unused),
            Ok(None)
        );
        assert_eq!(
            inbox.live_in(&all, &[], Read::WouldBlock, ReadWait::Polled(wait), unused),
            Ok(None)
        );
        assert_eq!(
            inbox.live_in(&all, &[], Read::WouldBlock, direct, || wait / 4),
            Ok(Some(wait * 3 / 4))
        );
        assert_eq!(
            inbox.live_in(&all, &[1], Read::Received(1, vec![7]), direct, unused),
            Ok(None)
        );
        assert_eq!(
            inbox
                .live_in(&all, &[], Read::Received(0, vec![8]), direct, unused)
                .unwrap_err(),
            "Wayland compositor disconnected"
        );
        assert_eq!(
            inbox.live_in(
                &Alloc::new(0),
                &[],
                Read::Received(2, vec![9]),
                direct,
                unused
            ),
            Err(String::new())
        );
        assert_eq!(inbox.pop(), Some(7));
        assert_eq!(inbox.pop(), None);
        assert_eq!(clocks.get(), 0);
        assert_eq!(inbox.pending, [1]);
    }

    #[test]
    fn turn_setup_and_poll_share_one_startup_deadline() {
        let none = Alloc::new(0);
        let mut schedule = Schedule::default();
        assert_eq!(schedule.wait, IDLE_WAIT);
        schedule.wait = Duration::ZERO;
        schedule.deadline = Some(Duration::ZERO);
        assert_eq!(
            schedule.begin_in(&none, IDLE_WAIT, IDLE_WAIT, Some),
            Err(String::new())
        );
        assert_eq!(schedule.wait, Duration::ZERO);
        let mut polls = 0;
        let mut poll = |stream: bool, wait| {
            polls += 1;
            assert_eq!(wait, IDLE_WAIT / 2);
            Ok(stream.then_some(IDLE_WAIT / 4))
        };
        assert_eq!(
            schedule.read_in(&none, Some, Some(true), &mut poll),
            Err(String::new())
        );
        schedule.deadline = Some(IDLE_WAIT / 2);
        schedule
            .begin_in(&none, IDLE_WAIT, IDLE_WAIT, Some)
            .unwrap();
        assert_eq!(
            schedule.read_in(&none, Some, Some(false), &mut poll),
            Ok(None)
        );
        assert_eq!(
            schedule.read_in(&none, Some, Some(true), &mut poll),
            Ok(Some(ReadWait::Polled(IDLE_WAIT / 4)))
        );
        schedule.deadline = None;
        assert_eq!(
            schedule.read_in(&none, |_| None, None, &mut poll),
            Ok(Some(ReadWait::Direct(IDLE_WAIT)))
        );
        assert_eq!(polls, 2);
    }

    #[test]
    fn expiry_precedes_even_a_zero_wait() {
        let idle = Duration::from_millis(100);
        let soon = Duration::from_millis(2);
        assert_eq!(budget(None, idle, |_: ()| None), Ok(idle));
        assert_eq!(budget(Some(soon), idle, Some), Ok(soon));
        assert_eq!(budget(Some(idle), soon, Some), Ok(soon));
        assert_eq!(budget(Some(soon), Duration::ZERO, Some), Ok(Duration::ZERO));
        assert!(budget(Some(Duration::ZERO), Duration::ZERO, Some).is_err());
        assert!(budget(Some(soon), idle, |_| None).is_err());
    }

    #[test]
    fn backoff_counts_only_unspent_direct_wait() {
        let idle = Duration::from_millis(100);
        let spent = Duration::from_millis(30);
        let direct = ReadWait::Direct(idle);
        assert_eq!(direct.timeout(), idle);
        assert_eq!(direct.backoff(|| spent), Some(idle - spent));
        assert_eq!(direct.backoff(|| idle), None);
        assert_eq!(direct.backoff(|| Duration::MAX), None);
        assert_eq!(ReadWait::Polled(idle).backoff(|| spent), None);
        let zero = ReadWait::Direct(Duration::ZERO);
        assert!(!zero.timeout().is_zero());
        assert_eq!(zero.backoff(|| Duration::ZERO), None);
    }

    #[test]
    fn wake_drain_is_bounded_and_charged_against_the_poll() {
        for (wait, millis) in [
            (Duration::ZERO, 0),
            (Duration::from_nanos(1), 1),
            (Duration::from_micros(1001), 2),
            (Duration::MAX, u16::MAX),
        ] {
            let mut attempts = 0;
            assert_eq!(
                wait_for_stream(
                    wait,
                    |ms| {
                        assert_eq!(ms, millis);
                        Ok::<_, ()>([false, true])
                    },
                    || {
                        attempts += 1;
                        Ok(true)
                    },
                    || Duration::ZERO
                ),
                Ok(None)
            );
            assert_eq!(attempts, 64);
        }
        let mut attempts = 0;
        let ms = Duration::from_millis;
        let remaining = wait_for_stream(
            ms(20),
            |n| {
                assert_eq!(n, 20);
                Ok::<_, ()>([true, true])
            },
            || {
                attempts += 1;
                Ok(attempts < 4)
            },
            || ms(8),
        );
        assert_eq!(remaining, Ok(Some(ms(12))));
        assert_eq!(attempts, 4);
        assert_eq!(
            wait_for_stream(
                ms(2),
                |_| Ok([true, false]),
                || Err("unexpected wake"),
                || ms(3)
            ),
            Ok(Some(ms(1)))
        );
        assert_eq!(
            wait_for_stream(ms(2), |_| Ok([true, true]), || Err("drain"), || ms(1)),
            Err("drain")
        );
        assert_eq!(
            wait_for_stream(ms(2), |_| Err("poll"), || Err("drain"), || ms(1)),
            Err("poll")
        );
    }

    #[test]
    fn eof_and_invalid_counts_leave_prior_rights_and_bytes_alone() {
        use std::rc::Rc;
        let no = Alloc::new(0);
        let mut inbox = Inbox::new_in(&Alloc::new(1)).unwrap();
        let first = Rc::new(1);
        let late = Rc::new(2);
        assert_eq!(
            inbox.accept_in(&no, b"abc", (1, vec![first.clone()])),
            Ok(true)
        );
        assert_eq!(
            inbox.accept_in(&no, b"", (0, vec![late.clone()])),
            Ok(false)
        );
        assert_eq!(
            inbox.accept_in(&no, b"x", (usize::MAX, vec![late.clone()])),
            Err(Error::Length)
        );
        assert_eq!(Rc::strong_count(&late), 1);
        assert_eq!(inbox.pending, b"a");
        assert_eq!(inbox.pop(), Some(first));
        assert_eq!(inbox.pop(), None);
    }

    #[test]
    fn drain_never_converts_rights_after_a_late_read_failure() {
        use std::rc::Rc;
        let owner = Rc::new(4);
        let frame = wire::Builder::new().message(1, 2).unwrap();
        for ending in [
            Ok(None),
            Ok(Some((0, Vec::new()))),
            Err(String::from("lost")),
        ] {
            let fails = ending.is_err();
            let mut events = [Ok(Some((frame.len(), vec![owner.clone()]))), ending].into_iter();
            let mut converted = 0;
            let admission = Alloc::UNLIMITED;
            let result = Inbox::drain_in(
                &admission,
                |buffer| {
                    buffer
                        .get_mut(..frame.len())
                        .unwrap()
                        .copy_from_slice(&frame);
                    events.next().unwrap()
                },
                |r| {
                    converted += 1;
                    *r
                },
            );
            if fails {
                assert_eq!(result.unwrap_err(), "lost");
                assert_eq!(converted, 0);
            } else {
                let (messages, rights) = result.unwrap();
                assert_eq!(messages.len(), 1);
                assert_eq!(rights, [4]);
                assert_eq!(converted, 1);
            }
            assert_eq!(Rc::strong_count(&owner), 1);
        }
        let one = Alloc::new(1);
        assert_eq!(Error::Storage.message_in(&one, "peer"), "");
        assert!(one.admit_allocation().is_ok());
    }

    #[test]
    fn scripted_batches_are_whole_or_drop_all_rights() {
        use std::rc::Rc;
        let mut body = wire::Builder::new();
        body.u32(3);
        let frame = body.message(1, 0).unwrap();
        let unlimited = Alloc::UNLIMITED;
        let owner = Rc::new(5);
        let batch = |admission: &Alloc, partial: bool| {
            let mut inbox = Inbox::default();
            inbox
                .receive_in(&unlimited, &frame, vec![owner.clone(), Rc::new(6)])
                .unwrap();
            if partial {
                inbox.receive_in(&unlimited, &[1], Vec::new()).unwrap();
            }
            inbox.finish_in(admission, |r| *r)
        };
        assert_eq!(
            batch(&unlimited, true).unwrap_err(),
            "peer received a partial request"
        );
        assert_eq!(Rc::strong_count(&owner), 1);
        let mut succeeded = false;
        for attempts in 0..=5 {
            match batch(&Alloc::new(attempts), false) {
                Err(e) => assert!(e.is_empty()),
                Ok((messages, rights)) => {
                    assert_eq!(rights, [5, 6]);
                    assert_eq!(messages.len(), 1);
                    succeeded = true;
                    break;
                }
            }
            assert_eq!(Rc::strong_count(&owner), 1);
        }
        assert!(succeeded);
        assert_eq!(batch(&unlimited, false).unwrap().1, [5, 6]);
    }

    #[test]
    fn a_split_message_keeps_its_right_until_consumed_even_on_refusal() {
        let no = Alloc::new(0);
        assert!(matches!(Inbox::<u32>::new_in(&no), Err(Error::Storage)));
        let mut inbox = Inbox::new_in(&Alloc::new(1)).unwrap();
        let mut body = wire::Builder::new();
        body.u32(99);
        let encoded = body.message(2, 0).unwrap();
        let (start, rest) = encoded.split_at(3);
        inbox.receive_in(&no, start, vec![1, 2]).unwrap();
        assert_eq!(inbox.take_in(&no), Ok(None));
        inbox.receive_in(&no, rest, vec![3]).unwrap();
        assert_eq!(inbox.take_in(&no), Err(String::new()));
        assert_eq!(inbox.descriptors(), 3);
        let unlimited = Alloc::UNLIMITED;
        assert_eq!(
            inbox.take_in(&unlimited).unwrap().unwrap().payload,
            99u32.to_ne_bytes()
        );
        assert!(!inbox.has_bytes());
        assert_eq!(inbox.pop(), Some(1));
        inbox.push(4).unwrap();
        assert_eq!(
            core::array::from_fn(|_| inbox.pop()),
            [Some(2), Some(3), Some(4), None]
        );
    }

    #[test]
    fn refused_reads_drop_their_own_rights_only() {
        struct Right<'a>(&'a core::cell::Cell<usize>);
        impl Drop for Right<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let drops = core::cell::Cell::new(0);
        let no = Alloc::new(0);
        let mut inbox = Inbox::default();
        inbox.push(Right(&drops)).unwrap();
        assert_eq!(
            inbox.receive_in(&no, &[1], vec![Right(&drops)]),
            Err(Error::Storage)
        );
        assert_eq!(drops.get(), 1);
        assert_eq!(inbox.descriptors(), 1);
        for _ in 1..DESCRIPTORS {
            inbox.push(Right(&drops)).unwrap();
        }
        assert_eq!(
            inbox.receive_in(&no, &[1], vec![Right(&drops)]),
            Err(Error::Budget)
        );
        assert_eq!(drops.get(), 2);
        assert!(!inbox.has_bytes());
        drop(inbox);
        assert_eq!(drops.get(), DESCRIPTORS + 2);
    }

    #[test]
    fn filling_the_byte_budget_prevents_queuing_a_new_right() {
        let no = Alloc::new(0);
        let mut inbox = Inbox::new_in(&Alloc::new(1)).unwrap();
        for _ in 0..PENDING_BYTES / READ_BYTES {
            inbox.receive_in(&no, &[1; READ_BYTES], vec![]).unwrap();
        }
        assert_eq!(inbox.receive_in(&no, &[1], vec![7]), Err(Error::Budget));
        assert_eq!(inbox.descriptors(), 0);
    }
}
