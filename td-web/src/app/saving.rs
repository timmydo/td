//! A download never has a visible name until both the network and file
//! are complete. The worker and the UI race only at publication.
use super::*;
use std::io::{self, ErrorKind};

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
    ) -> Result<(), save::Refusal> {
        self.total
            .store(length.unwrap_or(usize::MAX), Ordering::Release);
        self.progress(0);
        let mut written = 0;
        let mut piece = |part: &[u8]| -> io::Result<()> {
            if self.stopped() {
                return Err(ErrorKind::Interrupted.into());
            }
            written += part.len();
            if length.is_some_and(|n| written > n) {
                return Err(ErrorKind::InvalidData.into());
            }
            file.write_all(part)?;
            self.progress(written);
            Ok(())
        };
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
                piece(part).map_err(save::Refusal::Write)?;
            }
        } else {
            for part in body.chunks(td_fetch_client::Download::FRAME_CAPACITY) {
                piece(part).map_err(save::Refusal::Write)?;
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
    payload: Payload<'_>,
    state: &SaveState,
) -> Option<Cow<'static, str>> {
    let admission = &state.admission;
    let fetched;
    let (name, body, from, stream, length) = match &payload {
        Payload::Held(body, disposition) => (
            save::name(admission, disposition.as_deref(), &url),
            body.as_slice(),
            url,
            None,
            Some(body.len()),
        ),
        // GET only. A POST answer is eligible only while held.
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
                    (name, fetched.as_slice(), loaded.url, stream, length)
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
    if length.is_some_and(|n| n as u64 > fetch::MAX_DOWNLOAD) {
        return Some(Cow::Borrowed("not saved: download exceeds 64 MiB"));
    }
    let Ok(name) = name else {
        return Some(Cow::Borrowed("not saved: no memory"));
    };
    let result = save::store_with(
        admission,
        directory,
        &name,
        |file| state.write(file, body, stream, length),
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
        Err(save::Refusal::Write(why)) if why.kind() == ErrorKind::UnexpectedEof => {
            Cow::Borrowed("not saved: incomplete download")
        }
        Err(why) => why.message(admission),
    })
}
