//! One read-only local endpoint per worker process. No job or profile bytes.
use super::*;
use std::os::unix::{fs::FileTypeExt, net::UnixListener};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

const SOCKET: &str = "./health.sock";
const MAX_LINE: usize = 192;
/// Before the count of stopped slots, which ends the endpoint's line when
/// there are any. `worker diagnostics` leaves it out.
const STOPPED: &str = " stopped ";
const TIMEOUT: Duration = Duration::from_millis(750);
static HEALTH: OnceLock<Mutex<Stats>> = OnceLock::new();

#[derive(Clone, Copy)]
enum Slot {
    Connecting,
    Idle(Instant),
    Busy,
    Blocked,
    /// Blocked until a person settles it.
    Stopped,
    Offline,
}

pub(in super::super) enum Event {
    Heartbeat,
    Offer,
    Contact,
    Confirmed(bool),
    /// The forge settled the slot's job without this worker's verdict.
    Settled,
    Retry,
    Exit,
    /// Settling the job it marks, by itself.
    Blocked(&'static str),
    /// Takes no work again on this enrollment.
    Stopped(&'static str),
}

struct Stats {
    start: Instant,
    slots: [Slot; LIMIT as usize],
    count: u8,
    last: Option<Instant>,
    completed: u64,
    failed: u64,
    issue: Option<(&'static str, Instant)>,
}

impl Stats {
    fn new(count: u8, start: Instant) -> Self {
        Self {
            start,
            count,
            slots: [Slot::Connecting; LIMIT as usize],
            last: None,
            completed: 0,
            failed: 0,
            issue: None,
        }
    }

    fn record(&mut self, slot: u8, event: Event, now: Instant) {
        let Some(phase) = slot
            .checked_sub(1)
            .and_then(|i| self.slots.get_mut(usize::from(i)))
        else {
            return;
        };
        match event {
            Event::Heartbeat => {
                self.last = Some(now);
                *phase = Slot::Idle(now);
            }
            Event::Offer => *phase = Slot::Busy,
            Event::Contact => self.last = Some(now),
            Event::Confirmed(failed) => {
                self.completed = self.completed.saturating_add(1);
                if failed {
                    self.failed = self.failed.saturating_add(1);
                    self.issue = Some(("check", now));
                }
                *phase = Slot::Connecting;
            }
            // Not a completed check: no verdict of this worker counted.
            Event::Settled => {
                self.issue = Some(("settled", now));
                *phase = Slot::Connecting;
            }
            Event::Retry => {
                self.issue = Some(("transport", now));
                *phase = Slot::Offline;
            }
            Event::Exit => *phase = Slot::Offline,
            Event::Blocked(reason) | Event::Stopped(reason) => {
                let stopped = matches!(event, Event::Stopped(_));
                let reason = if matches!(phase, Slot::Busy) {
                    "assignment"
                } else {
                    reason
                };
                self.issue = Some((reason, now));
                *phase = if stopped {
                    Slot::Stopped
                } else {
                    Slot::Blocked
                };
            }
        }
    }

    fn line<'a>(&self, now: Instant, buf: &'a mut [u8]) -> io::Result<&'a str> {
        let age = |t| now.saturating_duration_since(t);
        let mut active = 0;
        let mut idle = 0;
        let mut blocked = 0;
        let mut stopped = 0;
        let mut connecting = false;
        let mut stale = false;
        for slot in self.slots.iter().take(self.count.into()) {
            match slot {
                Slot::Idle(t) if age(*t) <= pool::FRESH => idle += 1,
                Slot::Idle(_) => stale = true,
                Slot::Busy => active += 1,
                Slot::Connecting => connecting = true,
                Slot::Blocked => blocked += 1,
                Slot::Stopped => {
                    blocked += 1;
                    stopped += 1;
                }
                Slot::Offline => (),
            }
        }
        let state = if active > 0 {
            "busy"
        } else if idle > 0 {
            "idle"
        } else if stale {
            "stale"
        } else if connecting {
            "connecting"
        } else {
            "offline"
        };
        let mut contact = [0; 20];
        let last = match self.last {
            Some(t) => format_into(&mut contact, format_args!("{}", age(t).as_secs()))
                .map_err(|_| invalid())?,
            None => "-",
        };
        let mut since = [0; 20];
        let (reason, when) = match self.issue {
            Some((reason, t)) => (
                reason,
                format_into(&mut since, format_args!("{}", age(t).as_secs()))
                    .map_err(|_| invalid())?,
            ),
            None => ("none", "-"),
        };
        let mut waiting = [0; 16];
        let waiting = if stopped == 0 {
            ""
        } else {
            format_into(&mut waiting, format_args!("{STOPPED}{stopped}")).map_err(|_| invalid())?
        };
        format_into(
            buf,
            format_args!(
                "health {state} {last} {active} {idle} {blocked} {} {} {} {reason} {when}{waiting}\n",
                self.completed,
                self.failed,
                age(self.start).as_secs()
            ),
        )
        .map_err(|_| invalid())
    }
}

impl Mode {
    pub(in super::super) fn event(self, event: Event) {
        if let Self::Slot(slot) = self {
            if let Some(mut stats) = HEALTH.get().and_then(|m| m.lock().ok()) {
                stats.record(slot, event, Instant::now());
            }
        }
    }
}

// The process serves one enrollment. Release the name before the
// directory lock so a subsequent supervisor can never serve old data.
pub(super) struct Guard(fs::Metadata);
fn current(socket: &fs::Metadata) -> bool {
    fs::symlink_metadata(SOCKET)
        .is_ok_and(|name| name.dev() == socket.dev() && name.ino() == socket.ino())
}

impl Drop for Guard {
    fn drop(&mut self) {
        if current(&self.0) {
            let _ = fs::remove_file(SOCKET);
        }
    }
}

pub(super) fn start(count: u8) -> io::Result<Guard> {
    // Recover the name left after an unclean exit under the supervisor lock.
    if fs::symlink_metadata(SOCKET).is_ok_and(|m| m.file_type().is_socket()) {
        fs::remove_file(SOCKET)?;
    }
    let listener = UnixListener::bind(SOCKET)?;
    let guard = Guard(fs::symlink_metadata(SOCKET)?);
    let stats = HEALTH.get_or_init(|| Mutex::new(Stats::new(count, Instant::now())));
    // Like the slot threads, this listener belongs to the foreground
    // command. A blocking accept needs no polling or heartbeat writes.
    thread::Builder::new().spawn(move || {
        for peer in listener.incoming() {
            let mut peer = match peer {
                Ok(peer) => peer,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let mut buf = [0; MAX_LINE];
            let Some(line) = stats
                .lock()
                .ok()
                .and_then(|s| s.line(Instant::now(), &mut buf).ok())
            else {
                break;
            };
            if peer.set_nonblocking(true).is_ok() {
                let _ = peer.write_all(line.as_bytes());
            }
        }
    })?;
    Ok(guard)
}

fn read(buf: &mut [u8; MAX_LINE]) -> Option<&str> {
    let name = fs::symlink_metadata(SOCKET).ok()?;
    if !name.file_type().is_socket() {
        return None;
    }
    let deadline = Instant::now() + TIMEOUT;
    let mut peer = td_fs::unix_connect_until(Path::new(SOCKET), deadline).ok()?;
    let mut used = 0;
    loop {
        peer.set_read_timeout(Some(deadline.checked_duration_since(Instant::now())?))
            .ok()?;
        let tail = buf.get_mut(used..).filter(|b| !b.is_empty())?;
        let n = peer.read(tail).ok()?;
        if n == 0 {
            break;
        }
        used += n;
    }
    if !current(&name) || Instant::now() >= deadline {
        return None;
    }
    std::str::from_utf8(buf.get(..used)?)
        .ok()?
        .strip_suffix('\n')
}

fn fields(line: &str, slots: u8) -> Option<[&str; 10]> {
    let mut parts = line.strip_prefix("health ")?.split(' ');
    let fields = std::array::from_fn(|_| parts.next().unwrap_or_default());
    let [state, last, active, idle, blocked, completed, failed, uptime, error, when] = fields;
    let number = |v: &str| {
        v.parse::<u64>()
            .ok()
            .filter(|_| v.bytes().all(|b| b.is_ascii_digit()))
    };
    let age = |v: &str| {
        v == "-" || number(v).is_some_and(|seconds| number(uptime).is_some_and(|s| seconds <= s))
    };
    if parts.next().is_some()
        || !matches!(state, "offline" | "busy" | "idle" | "connecting" | "stale")
        || (state == "busy") != (number(active)? > 0)
        || (state == "idle") != (number(active)? == 0 && number(idle)? > 0)
        || (number(idle)? > 0 && number(last)? > pool::FRESH.as_secs())
        || (last == "-" && (state == "stale" || number(completed)? > 0))
        || !matches!(
            error,
            "none"
                | "transport"
                | "protocol"
                | "assignment"
                | "check"
                | "local"
                | "clean"
                | "interrupted"
                | "settled"
        )
        || (error == "none") != (when == "-")
        || !age(last)
        || !age(when)
        || number(uptime).is_none()
        || number(active)?
            .checked_add(number(idle)?)?
            .checked_add(number(blocked)?)?
            > u64::from(slots)
        || number(failed)? > number(completed)?
    {
        return None;
    }
    Some(fields)
}

/// The stopped slots, which are among the blocked ones.
fn waiting(blocked: &str, stopped: &str) -> Option<u8> {
    let n = stopped.parse().ok()?;
    (stopped.bytes().all(|b| b.is_ascii_digit()) && (1..=blocked.parse().ok()?).contains(&n))
        .then_some(n)
}

pub(super) fn print(out: &mut impl Write, state: &str, slots: u8, machine: bool) -> io::Result<()> {
    let mut buf = [0; MAX_LINE];
    let data = if matches!(state, "running" | "draining") {
        read(&mut buf).and_then(|line| {
            let Some((line, stopped)) = line.split_once(STOPPED) else {
                return Some((fields(line, slots)?, 0));
            };
            let fields @ [_, _, _, _, blocked, ..] = fields(line, slots)?;
            Some((fields, waiting(blocked, stopped)?))
        })
    } else {
        return if machine {
            writeln!(out, "health offline - 0 0 0 0 0 0 none -")
        } else {
            Ok(())
        };
    };
    let Some(([link, age, active, idle, blocked, done, failed, uptime, error, when], stopped)) =
        data
    else {
        return if machine {
            writeln!(out, "health unavailable - 0 0 0 0 0 0 none -")
        } else {
            writeln!(out, "worker diagnostics unavailable")
        };
    };
    if machine {
        writeln!(
            out,
            "health {link} {age} {active} {idle} {blocked} {done} {failed} {uptime} {error} {when}"
        )
    } else {
        writeln!(
            out,
            "worker {link}, {active} active, {idle} idle, {blocked} blocked, {slots} configured"
        )?;
        if age == "-" {
            writeln!(out, "no scheduler contact yet")?;
        } else {
            writeln!(out, "last scheduler contact {age}s ago")?;
        }
        writeln!(out, "{done} completed, {failed} failed in {uptime}s")?;
        if error != "none" {
            writeln!(out, "last issue {error} {when}s ago")?;
        }
        if stopped > 0 {
            writeln!(
                out,
                "{stopped} blocked until a person acts: the worker's log names the slot and the \
                 cause; correct it and run `td-forge worker disable`; once that shows here as \
                 disabled, settle each `slot N JOB` still listed with the forge and run \
                 `td-forge worker acknowledge N JOB`; then run `td-forge worker enable`"
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_ages_and_disconnects_do_not_claim_idle_capacity() {
        let start = Instant::now();
        let mut stats = Stats::new(2, start);
        let mut buf = [0; MAX_LINE];
        assert_eq!(
            stats.line(start, &mut buf).unwrap(),
            "health connecting - 0 0 0 0 0 0 none -\n"
        );
        stats.record(1, Event::Heartbeat, start);
        stats.record(2, Event::Retry, start);
        let now = start + pool::FRESH;
        assert_eq!(
            stats.line(now, &mut buf).unwrap(),
            "health idle 15 0 1 0 0 0 15 transport 15\n"
        );
        let later = now + Duration::from_secs(1);
        assert_eq!(
            stats.line(later, &mut buf).unwrap(),
            "health stale 16 0 0 0 0 0 16 transport 16\n"
        );
        stats.record(1, Event::Retry, later);
        assert_eq!(
            stats.line(later, &mut buf).unwrap(),
            "health offline 16 0 0 0 0 0 16 transport 0\n"
        );
        stats.record(2, Event::Heartbeat, later);
        assert_eq!(
            stats.line(later, &mut buf).unwrap(),
            "health idle 0 0 1 0 0 0 16 transport 0\n"
        );
    }

    #[test]
    fn interrupted_offers_and_confirmed_failures_are_separate() {
        let start = Instant::now();
        let mut stats = Stats::new(2, start);
        let mut buf = [0; MAX_LINE];
        stats.record(1, Event::Offer, start);
        stats.record(1, Event::Stopped("local"), start);
        stats.record(2, Event::Offer, start);
        stats.record(2, Event::Contact, start);
        let later = start + Duration::from_secs(260);
        assert_eq!(
            stats.line(later, &mut buf).unwrap(),
            "health busy 260 1 0 1 0 0 260 assignment 260 stopped 1\n"
        );
        // One that runs a clean check by itself waits for no person.
        stats.record(1, Event::Blocked("clean"), start);
        let line = stats.line(later, &mut buf).unwrap().to_owned();
        assert_eq!(line, "health busy 260 1 0 1 0 0 260 clean 260\n");
        assert!(fields(line.trim_end(), 2).is_some());
        // One that settles its job by itself is blocked, not stopped.
        stats.record(1, Event::Blocked("interrupted"), start);
        assert_eq!(
            stats.line(later, &mut buf).unwrap(),
            "health busy 260 1 0 1 0 0 260 interrupted 260\n"
        );
        stats.record(2, Event::Contact, later);
        stats.record(2, Event::Confirmed(true), later);
        stats.record(2, Event::Heartbeat, later);
        assert_eq!(
            stats.line(later, &mut buf).unwrap(),
            "health idle 0 0 1 1 1 1 260 check 0\n"
        );
        // A discarded report frees the slot but counts as no check.
        stats.record(2, Event::Offer, later);
        stats.record(2, Event::Contact, later);
        stats.record(2, Event::Settled, later);
        stats.record(2, Event::Heartbeat, later);
        let line = stats.line(later, &mut buf).unwrap().to_owned();
        assert_eq!(line, "health idle 0 0 1 1 1 1 260 settled 0\n");
        assert!(fields(line.trim_end(), 2).is_some());
    }

    #[test]
    fn reject_arbitrary_or_inconsistent_local_responses() {
        assert_eq!(waiting("2", "1"), Some(1));
        for (blocked, stopped) in [("1", "2"), ("0", "0"), ("1", "0"), ("1", "+1"), ("1", "")] {
            assert_eq!(waiting(blocked, stopped), None, "{stopped} of {blocked}");
        }
        let good = "health idle 3 0 1 1 42 2 450 check 83";
        assert!(fields(good, 2).is_some());
        assert!(fields(good, 1).is_none());
        for bad in [
            "health idle 3 0 1 0 42 2 450 check 83\nsecret",
            "health idle 3 0 1 0 42 2 450 text 83",
            "health idle - 0 1 0 42 2 450 check 83",
            "health idle 60 0 1 0 0 0 90 none -",
            "health busy 16 1 1 0 0 0 90 none -",
            "health idle 3 1 1 0 42 2 450 check 83",
            "health stale 3 0 1 0 42 2 450 check 83",
            "health idle 3 0 1 0 42 43 450 check 83",
            "health idle 3 0 1 0 42 2 450 check 451",
            "health idle 3 0 1 0 42 2 450 none 83",
            "health idle 3 0 1 0 42 2 450 check -",
            "health idle 3 0 1 0 42 2 450 check 83 extra",
        ] {
            assert!(fields(bad, 2).is_none(), "{bad}");
        }
    }
}
