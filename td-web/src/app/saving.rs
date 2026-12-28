//! A download never has a visible name until both the network and file
//! are complete. The worker and the UI race only at publication.
use super::*;
use std::io::ErrorKind;

/// The saves out at once. Each holds a thread and one of the fetch
/// service's stream places, for as long as its file takes; they are
/// counted beside `MAX_WORKERS`, so that none keeps a page waiting.
pub(crate) const MAX_SAVES: usize = 4;
/// A save's thread holds a frame and a head on it, and decodes nothing.
pub(crate) const SAVE_STACK: usize = 512 << 10;
/// Every place is taken.
pub(super) const SAVES_FULL: &str =
    "not saved: four downloads are under way; wait for one, or cancel one with Ctrl+J";
/// A save past this many bytes is ended by its row in the list alone: a
/// stray `Escape`, or a window closed without a second thought, does not
/// throw hours away.
pub(super) const LONG: usize = 64 << 20;
/// Said at the first asking to close, until something else is done.
pub(super) const CLOSE_AGAIN: &str =
    "a download is under way and would be lost; close again to close anyway";

/// The window's saves, the newest first.
#[derive(Default)]
pub(super) struct Saves([Option<Saving>; MAX_SAVES]);

impl Saves {
    pub(super) fn is_some(&self) -> bool {
        self.iter().next().is_some()
    }

    #[cfg(test)]
    pub(super) fn is_none(&self) -> bool {
        !self.is_some()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &Saving> {
        self.0.iter().flatten()
    }

    pub(super) fn iter_mut(&mut self) -> impl Iterator<Item = &mut Saving> {
        self.0.iter_mut().flatten()
    }

    pub(super) fn full(&self) -> bool {
        self.0.iter().all(Option::is_some)
    }

    /// Whether a file from `url` is being saved already.
    pub(super) fn has(&self, url: &Url) -> bool {
        self.iter().any(|job| job.visible && *job.url == *url)
    }

    /// Whether closing the window would lose more than `LONG` bytes: of one
    /// still fetching, since it waits for the others.
    pub(super) fn long(&self) -> bool {
        self.iter().any(|job| job.fetching() && job.long())
    }

    /// The least number none has, for one to `add`.
    pub(super) fn number(&self) -> usize {
        (1..=MAX_SAVES)
            .find(|n| self.iter().all(|job| job.number != *n))
            .unwrap_or(MAX_SAVES)
    }

    /// `job` as the newest, for a caller that found this not `full`.
    pub(super) fn add(&mut self, job: Saving) {
        let Some(at) = self.0.iter().position(Option::is_none) else {
            return;
        };
        if let Some(moved) = self.0.get_mut(..=at) {
            moved.rotate_right(1);
        }
        if let Some(first) = self.0.first_mut() {
            *first = Some(job);
        }
    }

    /// The first `done` says so of, taken out; the others keep their order.
    pub(super) fn take(&mut self, done: impl FnMut(&Saving) -> bool) -> Option<Saving> {
        let mut done = done;
        let at = self
            .0
            .iter()
            .position(|slot| slot.as_ref().is_some_and(&mut done))?;
        let taken = self.0.get_mut(at).and_then(Option::take);
        if let Some(rest) = self.0.get_mut(at..) {
            rest.rotate_left(1);
        }
        taken
    }
}

impl Saving {
    fn fetching(&self) -> bool {
        self.state.phase.load(Ordering::SeqCst) == FETCHING
    }

    /// Whether cancelling it would lose more than `LONG` bytes.
    pub(super) fn long(&self) -> bool {
        let written = self.state.written.load(Ordering::Acquire);
        self.open() && written != usize::MAX && written > LONG
    }

    /// Whether it can still be cancelled.
    pub(super) fn open(&self) -> bool {
        matches!(
            self.state.phase.load(Ordering::SeqCst),
            FETCHING | WRITING | SYNCING
        )
    }
}

impl SaveState {
    pub(super) fn cancel(&self) -> bool {
        self.phase
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |old| {
                matches!(old, FETCHING | WRITING | SYNCING).then_some(STOPPED)
            })
            .is_ok()
    }

    fn stopped(&self) -> bool {
        self.phase.load(Ordering::SeqCst) == STOPPED
    }

    pub(super) fn publish(&self) -> bool {
        self.phase
            .compare_exchange(SYNCING, PUBLISHING, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub(super) fn detail<'a>(&self, buffer: &'a mut [u8]) -> &'a str {
        let phase = self.phase.load(Ordering::SeqCst);
        let written = self.written.load(Ordering::Acquire);
        let total = self.total.load(Ordering::Acquire);
        match phase {
            SYNCING => "Syncing file",
            PUBLISHING => "Publishing file",
            STOPPED => "Download stopped",
            FETCHING if written == usize::MAX => "Fetching from server",
            _ if written == usize::MAX => "Preparing file",
            _ => {
                let verb = if phase == FETCHING {
                    "Downloaded"
                } else {
                    "Writing"
                };
                if total == usize::MAX {
                    td_alloc::format_into(buffer, format_args!("{verb} {written} bytes"))
                } else {
                    td_alloc::format_into(buffer, format_args!("{verb} {written} of {total} bytes"))
                }
                .unwrap_or("Saving file")
            }
        }
    }

    fn progress(&self, bytes: usize) {
        self.written.store(bytes, Ordering::Release);
    }

    pub(super) fn write(
        &self,
        file: &mut impl std::io::Write,
        body: &[u8],
        stream: Option<td_fetch_client::Download>,
        length: Option<usize>,
        mut room: impl FnMut(u64) -> Result<(), save::Refusal>,
    ) -> Result<(), save::Refusal> {
        self.total
            .store(length.unwrap_or(usize::MAX), Ordering::Release);
        self.progress(0);
        let mut written = 0usize;
        let mut piece = |part: &[u8]| -> Result<(), save::Refusal> {
            if self.stopped() {
                return Err(save::Refusal::Write(ErrorKind::Interrupted.into()));
            }
            written = written
                .checked_add(part.len())
                .ok_or_else(|| save::Refusal::Write(ErrorKind::InvalidData.into()))?;
            if length.is_some_and(|n| written > n) {
                return Err(save::Refusal::Write(ErrorKind::InvalidData.into()));
            }
            room(part.len() as u64)?;
            file.write_all(part).map_err(save::Refusal::Write)?;
            self.progress(written);
            Ok(())
        };
        for part in body.chunks(td_fetch_client::Download::FRAME_CAPACITY) {
            piece(part)?;
        }
        if let Some(mut stream) = stream {
            let mut scratch = [0; td_fetch_client::Download::FRAME_CAPACITY];
            loop {
                let count = stream
                    .pull_available(&mut scratch, &|| self.stopped())
                    .map_err(save::Refusal::Stream)?;
                if count == 0 {
                    break;
                }
                let part = scratch
                    .get(..count)
                    .ok_or_else(|| save::Refusal::Write(ErrorKind::InvalidData.into()))?;
                piece(part)?;
            }
        }
        if length.is_some_and(|n| written != n) {
            return Err(save::Refusal::Write(ErrorKind::UnexpectedEof.into()));
        }
        self.phase
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |old| {
                matches!(old, FETCHING | WRITING).then_some(SYNCING)
            })
            .map_err(|_| save::Refusal::Write(ErrorKind::Interrupted.into()))?;
        Ok(())
    }
}

pub(super) enum Payload<'a> {
    Held(document::Held, Option<String>),
    Get(fetch::Resent, Screen<'a>),
}

pub(super) fn saved(
    fetcher: &dyn fetch::Fetcher,
    cookies: &Cookies,
    directory: &File,
    url: Url,
    mut payload: Payload<'_>,
    state: &SaveState,
) -> Option<Cow<'static, str>> {
    let admission = &state.admission;
    let fetched;
    let (name, body, from, stream, tail, length) = match &mut payload {
        Payload::Held(body, name) => (
            name.take()
                .map_or_else(|| save::name(admission, None, &url), Ok),
            body.as_slice(),
            match fetcher
                .address_budget()
                .ok()
                .and_then(|b| crate::address::Held::url(&b, url, None).ok())
            {
                Some(held) => held,
                None => return Some(Cow::Borrowed("not saved: no memory")),
            },
            None,
            body.tail.as_ref(),
            body.length,
        ),
        // GET only. A POST answer is eligible only while held: asking for
        // it again would send the form again.
        Payload::Get(first, screen) => {
            match fetch::download(screen, fetcher, cookies, url, first.share(), &|| {
                state.stopped()
            }) {
                Ok((loaded, stream)) if save::complete(loaded.reply.status) => {
                    let reply = loaded.reply;
                    let disposition = reply
                        .attachment()
                        .and_then(|i| reply.headers.get(i))
                        .map(|(_, value)| value.as_str())
                        .or_else(|| reply.header("content-disposition"));
                    let name = save::name(admission, disposition, &loaded.url);
                    let length = if stream.is_some() {
                        reply
                            .header("content-length")
                            .and_then(|s| s.trim().parse().ok())
                    } else {
                        Some(reply.body.len())
                    };
                    fetched = reply.body;
                    (name, fetched.as_slice(), loaded.url, stream, None, length)
                }
                Ok((loaded, _)) => {
                    return Some(status_message(
                        admission,
                        format_args!("not saved: the server answered {}", loaded.reply.status),
                        "not saved: the server did not return a successful status",
                    ))
                }
                Err(_) if state.stopped() => return None,
                Err(why) => {
                    return Some(status_message(
                        admission,
                        format_args!("not saved: {why}"),
                        "not saved: fetch failed",
                    ))
                }
            }
        }
    };
    if state.stopped() {
        return None;
    }
    let space = || td_fs::space(directory);
    let mut room = match save::Room::new(space, length.map(|n| n as u64)) {
        Ok(room) => room,
        Err(why) => return Some(why.message(admission)),
    };
    let Ok(name) = name else {
        return Some(Cow::Borrowed("not saved: no memory"));
    };
    let result = save::store_with(
        admission,
        directory,
        &name,
        |file| {
            let stream = match tail {
                Some(tail) => Some(
                    tail.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                        .ok_or_else(|| save::Refusal::Write(ErrorKind::NotConnected.into()))?,
                ),
                None => stream,
            };
            state.write(file, body, stream, length, |step| room.step(step))
        },
        || state.publish(),
    );
    let written = state.written.load(Ordering::Acquire);
    // The message is also a line of the list of downloads.
    let digits = written.checked_ilog10().map_or(1, |log| log as usize + 1);
    let room = state
        .columns
        .saturating_sub("saved  bytes of ".len() + digits);
    let from = shown::bare(&from, room.clamp(MIN_SAVED_URL, MAX_SAVED_URL));
    Some(match result {
        Ok(save::Stored { name, unsynced: None }) => status_message(
            admission,
            format_args!("saved {written} bytes of {from} in Downloads as {name}"),
            "saved in Downloads",
        ),
        Ok(save::Stored { name, unsynced: Some(why) }) => status_message(
            admission,
            format_args!(
                "saved {written} bytes of {from} in Downloads as {name}, but Downloads could not be \
             synced: {why}"),
            "saved in Downloads, but Downloads could not be synced",
        ),
        Err(_) if state.stopped() => return None,
        Err(save::Refusal::Write(why)) if why.kind() == ErrorKind::NotConnected => {
            Cow::Borrowed("not saved: the original connection was already used")
        }
        Err(save::Refusal::Write(why)) if why.kind() == ErrorKind::UnexpectedEof => {
            Cow::Borrowed("not saved: incomplete download")
        }
        Err(why) => why.message(admission),
    })
}
