//! The service that copies accounts, and the desk where the operator's
//! command hands it an account and the sign-in there. That is kept nowhere
//! else, so a service that ends forgets it and has to be given it again.
//!
//! Whoever comes to the desk is told `free`, or `busy` and the account that
//! is being copied. An answer is the rest of the visit: fields that a NUL
//! ends each, `copy` with all that a copy needs, or `stop` and an account.
//! One that was understood gets `ok`. The desk sees one after the other, and
//! the command opens the copy in the store between the two, so no other
//! account can come between.
use super::{
    super::{
        serve::{Ending, Process, Said, CLOCK},
        settings::{Secret, Unready},
        Copy, Halt, Space,
    },
    remote::{Basic, Https},
};
use crate::{
    config::endpoint::HttpsUri,
    ids::{AccountId, StoreEpoch},
    network_time,
    ports::Error,
    smtp_receiving::Control,
};
use std::{
    cell::Cell,
    io::{ErrorKind, Read, Write},
    net::Shutdown,
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
    sync::{mpsc::sync_channel, Mutex},
    thread,
    time::{Duration, Instant},
};
use td_alloc::{Budget, Buffer};
use td_crypto::TrustStore;

/// The longest visit: more than its fields may have together.
const VISIT: usize = 8 << 10;
/// How long the other end of the desk may take for each part of a visit. The
/// command opens the copy between two of them.
const PATIENCE: Duration = Duration::from_secs(90);
/// How often the two threads look for something new.
const TURN: Duration = Duration::from_millis(100);

/// What the command hands in. A run may begin again from it, so nothing that a
/// run uses up is in it: that is in the store.
#[derive(Clone, Copy)]
pub struct Handed<'a> {
    pub account: AccountId,
    pub epoch: StoreEpoch,
    /// The number that the store gave the run.
    pub run: u64,
    pub space: Space,
    /// Whether only what is new there is still to come.
    pub only_new: bool,
    /// The address of the session there, and who signs in.
    pub session: &'a str,
    pub login: &'a str,
    pub password: &'a str,
}

/// Whether `session` can be the address of a session, and whether `login` and
/// `password` can be a sign-in, all as long as the store and the desk take.
pub fn possible(
    budget: &Budget,
    session: &str,
    login: &str,
    password: &str,
) -> Result<(bool, bool), Error> {
    let is_one = session.len() <= 255 && HttpsUri::parse(session).is_ok();
    let signs_in = match Basic::new(budget, login, password) {
        Ok(_) => login.len() <= 255,
        Err(Error::Invalid) => false,
        Err(error) => return Err(error),
    };
    Ok((is_one, signs_in))
}

/// Why a visitor hears nothing at the desk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Away {
    /// Nobody who copies is there.
    Nobody,
    /// Somebody is there, who sees to another visitor or is stuck.
    Silent,
}

impl From<Error> for Away {
    fn from(error: Error) -> Self {
        match error {
            Error::Deadline => Self::Silent,
            _ => Self::Nobody,
        }
    }
}

/// The command's end of the desk.
pub struct Visit {
    socket: UnixStream,
    busy: Option<AccountId>,
    patience: Duration,
}

impl Visit {
    /// Come to the desk at `path` and hear what is done there, all within
    /// `patience`, whatever the service does.
    pub fn new(path: &Path, patience: Duration) -> Result<Self, Away> {
        let end = Instant::now() + patience;
        let (say, come) = sync_channel(1);
        let path = path.to_path_buf();
        // Where too many wait to be seen to, the next one waits for a place,
        // for which there is no limit.
        let coming = move || drop(say.send(UnixStream::connect(path)));
        let coming = thread::Builder::new().spawn(coming);
        coming.map_err(|_| Away::Silent)?;
        let came = come.recv_timeout(patience).map_err(|_| Away::Silent)?;
        let mut socket = came.map_err(|_| Away::Nobody)?;
        let mut line = [0; 64];
        let line = read_line(&mut socket, &mut line, end)?;
        let busy = match line.strip_prefix("busy ") {
            Some(account) => Some(AccountId::parse(account).map_err(|_| Away::Nobody)?),
            None if line == "free" => None,
            None => return Err(Away::Nobody),
        };
        Ok(Self {
            socket,
            busy,
            patience,
        })
    }

    /// The account that is being copied.
    pub fn busy(&self) -> Option<AccountId> {
        self.busy
    }

    /// Hand in an account that the store has open.
    pub fn copy(self, handed: &Handed<'_>) -> Result<(), Error> {
        let Handed {
            account,
            epoch,
            run,
            space:
                Space {
                    store,
                    free,
                    backup,
                },
            only_new,
            session,
            login,
            password,
        } = *handed;
        let only_new = u64::from(only_new);
        let fields = format_args!(
            "copy\0{account}\0{epoch}\0{run}\0{store}\0{free}\0{backup}\0\
             {only_new}\0{session}\0{login}\0{password}\0"
        );
        self.say(fields)
    }

    /// End the copy of `account`, if it is under way.
    pub fn stop(self, account: AccountId) -> Result<(), Error> {
        self.say(format_args!("stop\0{account}\0"))
    }

    fn say(mut self, fields: std::fmt::Arguments<'_>) -> Result<(), Error> {
        let end = Instant::now() + self.patience;
        // The kernel has room for all of them.
        self.socket.set_write_timeout(Some(self.patience))?;
        self.socket.write_fmt(fields)?;
        self.socket.shutdown(Shutdown::Write)?;
        let mut line = [0; 64];
        match read_line(&mut self.socket, &mut line, end)? {
            "ok" => Ok(()),
            _ => Err(Error::Invalid),
        }
    }
}

/// One line without its end, all of it before `end`.
fn read_line<'l>(
    from: &mut UnixStream,
    line: &'l mut [u8; 64],
    end: Instant,
) -> Result<&'l str, Error> {
    let mut length = 0;
    loop {
        let one = line.get_mut(length..=length).ok_or(Error::Invalid)?;
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Error::Deadline);
        }
        from.set_read_timeout(Some(left))?;
        from.read_exact(one).map_err(|error| match error.kind() {
            ErrorKind::WouldBlock | ErrorKind::TimedOut => Error::Deadline,
            _ => error.into(),
        })?;
        if one == b"\n" {
            break;
        }
        length += 1;
    }
    let line = line.get(..length).ok_or(Error::Invalid)?;
    std::str::from_utf8(line).map_err(|_| Error::Invalid)
}

/// An account to copy, as it was handed in.
struct Job {
    text: Secret,
    account: AccountId,
    epoch: StoreEpoch,
    run: u64,
    space: Space,
    only_new: bool,
    basic: Basic,
}

impl Job {
    fn session(&self) -> &str {
        fields(&self.text).nth(8).unwrap_or_default()
    }
}

fn fields(text: &Secret) -> impl Iterator<Item = &str> {
    let text = std::str::from_utf8(text.bytes()).unwrap_or_default();
    text.split_terminator('\0')
}

/// What a visitor says.
enum Asked {
    Stop(AccountId),
    Copy {
        account: AccountId,
        epoch: StoreEpoch,
        numbers: [u64; 5],
        basic: Basic,
    },
}

impl Asked {
    fn read(text: &Secret, budget: &Budget) -> Result<Self, Error> {
        let mut all = fields(text);
        let mut next = || all.next().ok_or(Error::Invalid);
        let what = next()?;
        let account = AccountId::parse(next()?).map_err(|_| Error::Invalid)?;
        match what {
            "stop" => return Ok(Self::Stop(account)),
            "copy" => {}
            _ => return Err(Error::Invalid),
        }
        let epoch = StoreEpoch::parse(next()?).map_err(|_| Error::Invalid)?;
        let mut numbers = [0; 5];
        for number in &mut numbers {
            *number = next()?.parse().map_err(|_| Error::Invalid)?;
        }
        let _session = next()?;
        let basic = Basic::new(budget, next()?, next()?)?;
        Ok(Self::Copy {
            account,
            epoch,
            numbers,
            basic,
        })
    }
}

/// What the two threads know together.
#[derive(Default)]
struct Slot {
    /// The account that is copied now.
    busy: Option<AccountId>,
    /// What comes after it, or in its place.
    next: Option<Job>,
    /// The one that is copied now is to end.
    over: bool,
}

impl Process<'_> {
    /// Copy the accounts that the operator hands in at `desk`, one at a time,
    /// from servers that one of `trust` vouches for. `executable` is this
    /// program, which looks names up in a process of its own.
    pub fn copy(
        &self,
        desk: &UnixListener,
        executable: &Path,
        trust: &TrustStore,
    ) -> Result<(), Error> {
        desk.set_nonblocking(true)?;
        let slot = Mutex::new(Slot::default());
        thread::scope(|scope| {
            let copying = scope.spawn(|| {
                let _end = Ending(self.stop);
                self.copying(&slot, executable, trust)
            });
            let _end = Ending(self.stop);
            let done = self.attend(desk, &slot);
            self.stop.stop();
            copying.join().map_err(|_| Error::WriterStopped)??;
            done
        })
    }

    /// See to the visitors, also while the clock cannot be used: then no
    /// copy goes on, and the commands hand none in.
    fn attend(&self, desk: &UnixListener, slot: &Mutex<Slot>) -> Result<(), Error> {
        let (mut said, mut looked) = (None, Instant::now());
        while !self.stop.stop_requested() {
            if said.is_none() || looked.elapsed() >= CLOCK {
                let now = self.now();
                if said != Some(now) {
                    (self.say)(now);
                    said = Some(now);
                }
                looked = Instant::now();
            }
            match desk.accept() {
                // Whoever leaves without a word only looked.
                Ok((visitor, _)) => drop(self.visited(visitor, slot)),
                Err(_) => self.stop.pause(TURN),
            }
        }
        Ok(())
    }

    /// What the service waits for.
    fn now(&self) -> Said {
        match network_time::usable(self.time) {
            true => Said::Ready,
            false => Said::Waiting(Unready::Clock),
        }
    }

    /// See to one visitor.
    fn visited(&self, mut visitor: UnixStream, slot: &Mutex<Slot>) -> Result<(), Error> {
        visitor.set_nonblocking(false)?;
        visitor.set_read_timeout(Some(PATIENCE))?;
        visitor.set_write_timeout(Some(PATIENCE))?;
        let busy = {
            let slot = slot.lock().map_err(|_| Error::Busy)?;
            slot.next.as_ref().map(|job| job.account).or(slot.busy)
        };
        match busy {
            Some(account) => writeln!(visitor, "busy {account}")?,
            None => visitor.write_all(b"free\n")?,
        }
        let budget = self.store.budget;
        let text = Buffer::filled(budget, VISIT, 0).map_err(|_| Error::Capacity)?;
        let mut text = Secret::new(text);
        let mut length = 0;
        loop {
            let rest = text.bytes_mut().get_mut(length..).unwrap_or_default();
            if rest.is_empty() {
                return Err(Error::Invalid);
            }
            match visitor.read(rest)? {
                0 => break,
                read => length += read,
            }
        }
        match Asked::read(&text, budget)? {
            Asked::Stop(account) => {
                let mut slot = slot.lock().map_err(|_| Error::Busy)?;
                slot.next = slot.next.take().filter(|job| job.account != account);
                slot.over |= slot.busy == Some(account);
            }
            Asked::Copy {
                account,
                epoch,
                numbers: [run, store, free, backup, only_new],
                basic,
            } if busy.is_none_or(|busy| busy == account) => {
                let job = Job {
                    text,
                    account,
                    epoch,
                    run,
                    space: Space {
                        store,
                        free,
                        backup,
                    },
                    only_new: only_new != 0,
                    basic,
                };
                slot.lock().map_err(|_| Error::Busy)?.next = Some(job);
            }
            Asked::Copy { .. } => return Err(Error::Invalid),
        }
        visitor.write_all(b"ok\n")?;
        Ok(())
    }

    /// Copy what was handed in, one after the other.
    fn copying(
        &self,
        slot: &Mutex<Slot>,
        executable: &Path,
        trust: &TrustStore,
    ) -> Result<(), Error> {
        while !self.stop.stop_requested() {
            let job = {
                let mut slot = slot.lock().map_err(|_| Error::Busy)?;
                let job = slot.next.take();
                slot.busy = job.as_ref().map(|job| job.account);
                slot.over = false;
                job
            };
            let Some(job) = job else {
                self.stop.pause(TURN);
                continue;
            };
            let usable = || network_time::usable(self.time);
            // How the clock was a second ago at most.
            let clock = Cell::new((usable(), Instant::now()));
            let go_on = || {
                if clock.get().1.elapsed() >= CLOCK {
                    clock.set((usable(), Instant::now()));
                }
                clock.get().0 && goes_on(self.stop, slot)
            };
            let wait = |time: Duration| {
                let begun = Instant::now();
                while go_on() {
                    let left = time.saturating_sub(begun.elapsed());
                    if left.is_zero() {
                        return true;
                    }
                    self.stop.pause(left.min(TURN));
                }
                false
            };
            let copy = Copy {
                store: self.store,
                epoch: job.epoch,
                account: job.account,
                run: job.run,
                space: job.space,
                only_new: job.only_new,
                wait: &wait,
                usable: &usable,
            };
            let session = job.session();
            let done = loop {
                if !usable() {
                    if !goes_on(self.stop, slot) {
                        break Err(Halt::Ending);
                    }
                    self.stop.pause(CLOCK);
                    continue;
                }
                clock.set((true, Instant::now()));
                let there = Https::new(executable, session, trust, &job.basic, &go_on);
                let done = copy.run(there, session);
                // One that nobody else ended waits for the clock.
                if done != Err(Halt::Ending) || !goes_on(self.stop, slot) {
                    break done;
                }
            };
            // What became of it is in the store, for the operator.
            if let Err(Halt::Store(error)) = done {
                (self.say)(Said::Waiting(Unready::Store(error)));
                (self.say)(self.now());
            }
        }
        Ok(())
    }
}

/// Whether the copy that is under way is to go on.
fn goes_on(stop: &Control, slot: &Mutex<Slot>) -> bool {
    let wanted = |slot: &Slot| slot.next.is_none() && !slot.over;
    !stop.stop_requested() && slot.lock().is_ok_and(|slot| wanted(&slot))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use td_fs::TempDir;

    const PATIENCE: Duration = Duration::from_millis(300);

    fn away(path: &Path) -> Away {
        let begun = Instant::now();
        let away = Visit::new(path, PATIENCE).err().unwrap();
        assert!(begun.elapsed() < 10 * PATIENCE, "{:?}", begun.elapsed());
        away
    }

    #[test]
    fn a_visit_ends_in_time_whatever_the_service_does() {
        let place = TempDir::new("td-mta-desk").unwrap();
        let path = place.path().join("desk");
        assert_eq!(away(&path), Away::Nobody);
        let desk = UnixListener::bind(&path).unwrap();
        thread::scope(|scope| {
            let desk = &desk;
            let next = |line: &'static [u8], pause: Duration| {
                scope.spawn(move || {
                    let mut visitor = desk.accept().unwrap().0;
                    for one in line {
                        if visitor.write_all(&[*one]).is_err() {
                            break;
                        }
                        thread::sleep(pause);
                    }
                    visitor
                })
            };
            for line in [&b""[..], b"hello\n", b"busy me\n", &[b'x'; 64], b"\xff\n"] {
                let visitor = next(line, Duration::ZERO);
                // It hangs up behind that.
                let hangs_up = scope.spawn(move || drop(visitor.join()));
                assert_eq!(away(&path), Away::Nobody, "{line:?}");
                hangs_up.join().unwrap();
            }
            // Each part comes in time, and all of them do not.
            let visitor = next(&[b'x'; 40], PATIENCE / 3);
            assert_eq!(away(&path), Away::Silent);
            visitor.join().unwrap();
            // Nor does it say in time that it heard.
            let visitor = next(b"free\n", Duration::ZERO);
            let visit = Visit::new(&path, PATIENCE).unwrap();
            let visitor = visitor.join().unwrap();
            let told = visit.stop(AccountId::from_bytes([1; 16]));
            assert_eq!(told, Err(Error::Deadline));
            drop(visitor);
        });

        // It sees to nobody, until no more can even wait.
        let come = AtomicU64::new(0);
        thread::scope(|scope| {
            scope.spawn(|| {
                while UnixStream::connect(&path).is_ok() {
                    come.fetch_add(1, Ordering::Relaxed);
                }
            });
            loop {
                let before = come.load(Ordering::Relaxed);
                thread::sleep(PATIENCE);
                if before > 0 && come.load(Ordering::Relaxed) == before {
                    break;
                }
            }
            assert_eq!(away(&path), Away::Silent);
            drop(desk);
        });
        assert_eq!(away(&path), Away::Nobody);
    }
}
