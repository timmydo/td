//! What ends an exchange. It has no limit on its length, as that would cut
//! off a client whose clone goes on, only one on standing still.
use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

/// The seconds an exchange waits for its peer while that moves less than
/// `PART`, and those its own work may take without a step.
const PATIENCE: u32 = 600;

/// What a peer has to send or take in `PATIENCE`: 7 KB a second, a
/// telephone line's modem. By it a push, which is held in memory, stays no
/// longer than eleven hours at the 256 MiB it may have.
const PART: u64 = 4 << 20;

/// The most that goes out in one step, as a pipe says only at the end of a
/// write how much it took.
const STEP: usize = 64 << 10;

/// The other end of an exchange.
pub(in crate::repository) struct Peer {
    waiting: AtomicBool,
    moved: AtomicU64,
}

impl Peer {
    pub const fn new() -> Self {
        Self {
            waiting: AtomicBool::new(false),
            moved: AtomicU64::new(0),
        }
    }

    pub fn paced<T>(&self, inner: T) -> Paced<'_, T> {
        Paced { inner, peer: self }
    }
}

/// That of this process's standard input and output.
static PEER: Peer = Peer::new();

/// A stream whose waits and bytes the watch sees.
pub(in crate::repository) struct Paced<'a, T> {
    inner: T,
    peer: &'a Peer,
}

impl<T> Paced<'_, T> {
    fn wait<R>(&mut self, step: impl FnOnce(&mut T) -> R) -> R {
        self.peer.waiting.store(true, Relaxed);
        let result = step(&mut self.inner);
        self.peer.waiting.store(false, Relaxed);
        result
    }

    fn moved(&self, result: io::Result<usize>) -> io::Result<usize> {
        if let Ok(n) = result {
            self.peer.moved.fetch_add(n as u64, Relaxed);
        }
        result
    }
}

impl<T: Read> Read for Paced<'_, T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let result = self.wait(|inner| inner.read(buf));
        self.moved(result)
    }
}

impl<T: Write> Write for Paced<'_, T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let part = buf.get(..STEP).unwrap_or(buf);
        let result = self.wait(|inner| inner.write(part));
        self.moved(result)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.wait(T::flush)
    }
}

/// Standard input, for whatever an exchange reads from its peer.
pub(in crate::repository) fn input() -> Paced<'static, io::StdinLock<'static>> {
    PEER.paced(io::stdin().lock())
}

pub(super) fn output<T: Write>(inner: T) -> Paced<'static, T> {
    PEER.paced(inner)
}

/// What a second's look finds.
#[derive(Clone, Copy)]
struct Look {
    waiting: bool,
    moved: u64,
    worked: u64,
}

#[derive(Debug, PartialEq)]
enum End {
    /// The peer moved only so many bytes while it was waited for.
    Peer(u64),
    Work,
}

/// Counts the looks, one a second. A machine that slept or had no time for
/// this process then takes nothing from either side's patience.
struct Watch {
    // How long the peer may take. The own work always has `PATIENCE`.
    patience: u32,
    // Whether own work without a step is an end at all.
    work: bool,
    // Where the peer's current part began, and the waiting since.
    part: u64,
    waited: u32,
    // The last step of any kind, and the work without one since.
    last: (u64, u64),
    still: u32,
}

impl Watch {
    fn new(patience: u32, work: bool) -> Self {
        Self {
            patience,
            work,
            part: 0,
            waited: 0,
            last: (0, 0),
            still: 0,
        }
    }

    fn look(&mut self, now: Look) -> Option<End> {
        let moved = now.moved.saturating_sub(self.part);
        if moved >= PART {
            self.part = now.moved;
            self.waited = 0;
        } else if now.waiting {
            self.waited += 1;
        }
        let last = (now.moved, now.worked);
        if now.waiting || last != self.last {
            self.last = last;
            self.still = 0;
        } else {
            self.still += 1;
        }
        if self.waited >= self.patience {
            return Some(End::Peer(moved));
        }
        (self.work && self.still >= PATIENCE).then_some(End::Work)
    }
}

/// A test shortens only the peer's wait, as the work of a loaded machine may
/// stand still for seconds.
fn patience() -> u32 {
    #[cfg(debug_assertions)]
    if let Some(seconds) =
        std::env::var_os("TD_FORGE_TEST_PATIENCE").and_then(|v| v.to_str()?.parse().ok())
    {
        return seconds;
    }
    PATIENCE
}

/// Why an exchange is ended.
pub(in crate::repository) struct Stop {
    end: End,
    patience: u32,
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.end {
            End::Peer(moved) => write!(
                f,
                "the forge waited {} seconds for the other end, which sent or took {moved} bytes in that time; at least {PART} keep an exchange open",
                self.patience
            ),
            End::Work => write!(f, "the forge's own work stood still for {PATIENCE} seconds"),
        }
    }
}

/// Watch the exchange with `peer` until it stands still, or until the
/// sender of `over` is dropped. Only who can end this process may ask for
/// `End::Work` with `work`: nothing else ends work that hangs.
pub(in crate::repository) fn stopped(peer: &Peer, over: &Receiver<()>, work: bool) -> Option<Stop> {
    let patience = patience();
    let mut watch = Watch::new(patience, work);
    while over.recv_timeout(Duration::from_secs(1)) == Err(RecvTimeoutError::Timeout) {
        // An index that is rebuilt serves every later reader, each of whom
        // would start it again.
        if objects::rebuilding() {
            continue;
        }
        let end = watch.look(Look {
            waiting: peer.waiting.load(Relaxed),
            moved: peer.moved.load(Relaxed),
            worked: crate::meter::steps(),
        });
        if let Some(end) = end {
            return Some(Stop { end, patience });
        }
    }
    None
}

/// Watch this process's exchange, and end the process when it stands still.
pub(super) fn watch() -> io::Result<()> {
    std::thread::Builder::new().spawn(|| {
        let (_open, over) = std::sync::mpsc::channel();
        if let Some(stop) = stopped(&PEER, &over, true) {
            tell(stop);
            std::process::exit(1)
        }
    })?;
    Ok(())
}

/// Say why. A peer that takes nothing may not take this either.
fn tell(stop: Stop) {
    let said = std::thread::Builder::new().spawn(move || {
        let advice = match stop.end {
            End::Peer(_) => "",
            End::Work => "; look at what is stored before you repeat a push, and tell the operator if it happens again",
        };
        let mut err = io::stderr().lock();
        let _ = writeln!(err, "td-forge: this exchange is ended: {stop}{advice}");
    });
    for _ in 0..50 {
        if said.as_ref().map_or(true, |said| said.is_finished()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Takes what is read from a disk so slow that each chunk has all of a
/// watch's patience, and fails where that would end the exchange.
#[cfg(test)]
pub(in crate::repository) struct SlowDisk(Watch, pub usize);

#[cfg(test)]
impl SlowDisk {
    pub fn new() -> Self {
        Self(Watch::new(PATIENCE, true), 0)
    }
}

#[cfg(test)]
impl Write for SlowDisk {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let worked = crate::meter::steps();
        self.1 += 1;
        for _ in 0..PATIENCE {
            let look = Look {
                waiting: false,
                moved: 0,
                worked,
            };
            if self.0.look(look).is_some() {
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The second, of `seconds`, at which an exchange is ended.
    fn ended(seconds: u32, look: impl Fn(u64) -> Look) -> Option<(u32, End)> {
        let mut watch = Watch::new(PATIENCE, true);
        (1..=seconds).find_map(|s| Some((s, watch.look(look(u64::from(s)))?)))
    }

    const DAY: u32 = 86_400;

    #[test]
    fn a_peer_that_goes_on_is_never_cut_off() {
        let at = |rate: u64| {
            ended(DAY, |s| Look {
                waiting: true,
                moved: rate * s,
                worked: 0,
            })
        };
        assert_eq!(at(1_600_000), None);
        // Each part ends on a whole second.
        assert_eq!(at(PART.div_ceil(600)), None);
        let slow = PART / 600;
        assert_eq!(at(slow), Some((600, End::Peer(slow * 600))));
    }

    #[test]
    fn a_peer_that_stops_is_cut_off_after_one_wait() {
        let stops = ended(DAY, |s| Look {
            waiting: true,
            moved: s.min(5000) * PART,
            worked: 0,
        });
        assert_eq!(stops, Some((5600, End::Peer(0))));
        // One that never says anything, as before.
        let silent = |_| Look {
            waiting: true,
            moved: 0,
            worked: 0,
        };
        assert_eq!(ended(DAY, silent), Some((600, End::Peer(0))));
    }

    #[test]
    fn a_part_that_came_is_never_the_reason() {
        let mut watch = Watch::new(1, true);
        let mut at = |moved| {
            watch.look(Look {
                waiting: true,
                moved,
                worked: 0,
            })
        };
        assert_eq!(at(PART), None);
        assert_eq!(at(2 * PART), None);
        assert_eq!(at(3 * PART - 1), Some(End::Peer(PART - 1)));
    }

    #[test]
    fn the_forges_own_work_costs_the_peer_nothing() {
        // Between two looks at waiting it works for 99 seconds.
        let rare = |s: u64| Look {
            waiting: s.is_multiple_of(100),
            moved: 0,
            worked: s,
        };
        assert_eq!(ended(59_999, rare), None);
        assert_eq!(ended(DAY, rare), Some((60_000, End::Peer(0))));
    }

    #[test]
    fn work_goes_on_as_long_as_it_takes_steps() {
        let work = |every: u64, until: u64| {
            ended(DAY, move |s| Look {
                waiting: false,
                moved: 0,
                worked: 1 + s.min(until) / every,
            })
        };
        assert_eq!(work(600, u64::MAX), None);
        assert_eq!(work(601, u64::MAX), Some((1201, End::Work)));
        assert_eq!(work(1, 5000), Some((5600, End::Work)));
    }

    #[test]
    fn work_that_nobody_can_end_is_no_end() {
        let mut watch = Watch::new(PATIENCE, false);
        let mut looks = |seconds: u32, waiting| {
            (0..seconds).find_map(|_| {
                watch.look(Look {
                    waiting,
                    moved: 0,
                    worked: 0,
                })
            })
        };
        assert_eq!(looks(DAY, false), None);
        // The wait for the peer counts all the same.
        assert_eq!(looks(599, true), None);
        assert_eq!(looks(1, true), Some(End::Peer(0)));
    }

    /// Notes at each step whether the peer is known to be waited for.
    struct Seen<'a>(&'a Peer, Vec<(usize, bool)>);

    impl Seen<'_> {
        fn step(&mut self, n: usize) -> usize {
            self.1.push((n, self.0.waiting.load(Relaxed)));
            n
        }
    }

    impl Read for Seen<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            Ok(self.step(buf.len()))
        }
    }

    impl Write for Seen<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(self.step(buf.len()))
        }
        fn flush(&mut self) -> io::Result<()> {
            self.step(0);
            Ok(())
        }
    }

    #[test]
    fn each_step_of_a_stream_is_seen() {
        let peer = Peer::new();
        let mut paced = Paced {
            inner: Seen(&peer, Vec::new()),
            peer: &peer,
        };
        // A pack of one piece still shows that it moves.
        paced.write_all(&vec![1; 2 * STEP + 1]).unwrap();
        assert_eq!(paced.read(&mut [0; 9]).unwrap(), 9);
        paced.flush().unwrap();
        let steps = [STEP, STEP, 1, 9, 0].map(|n| (n, true));
        assert_eq!(paced.inner.1, steps);
        assert!(!peer.waiting.load(Relaxed));
        assert_eq!(peer.moved.load(Relaxed), 2 * STEP as u64 + 10);
    }
}
