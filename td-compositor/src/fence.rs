//! The fence waiter: one thread that polls every held commit's sync file
//! and hands the runtime the commits that may apply.
//!
//! A sync file cannot be read, only polled: it is readable once its fences
//! have signalled. The thread takes the set to poll from the runtime under
//! its lock, polls with no lock held — so neither a slow fence nor a busy
//! runtime holds the other — and delivers under the lock, as the page-flip
//! reader delivers completions. The poll holds each descriptor it waits on
//! alive, so a commit the runtime lets go of meanwhile cannot have its
//! number reused under the poll. A held commit that is new to the set wakes
//! the thread through a pipe.

use crate::runtime::Runtime;
use std::fs::File;
use std::io::{ErrorKind, PipeReader, Read};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a held commit waits for its fences. One that has waited this long
/// applies without each buffer whose fence is still out.
pub(crate) const FENCE_BOUND: Duration = Duration::from_secs(3);

/// Consecutive held commits whose fences passed their bound, after which
/// the client is disconnected, as other budget violations are.
pub(crate) const MAX_FENCE_EXPIRIES: u8 = 3;

/// Whether a sync file's fences have signalled, asked without waiting. A
/// poll that fails answers no, and the commit's bound still ends the wait.
pub(crate) fn signalled(fence: &File) -> bool {
    let mut polled = [crate::sys::PollFd::readable(fence)];
    crate::sys::poll(&mut polled, 0).is_ok()
        && polled.first().is_some_and(crate::sys::PollFd::answered)
}

/// A timeout, hangup or error must never authorize a GPU read.
pub(crate) fn ready_for_read(fence: &impl std::os::fd::AsRawFd) -> bool {
    let mut polled = [crate::sys::PollFd::readable(fence)];
    crate::sys::poll(&mut polled, 0).is_ok()
        && polled.first().is_some_and(crate::sys::PollFd::read_ready)
}

/// The waiter's wake: a pipe whose both ends never block, the writer for
/// the runtime (`Runtime::set_fence_wake`) and the reader for the waiter.
pub(crate) fn wake_pipe() -> Result<(PipeReader, std::io::PipeWriter), String> {
    let (reader, writer) =
        std::io::pipe().map_err(|error| format!("fence waiter wake pipe: {error}"))?;
    crate::sys::make_nonblocking(&reader)?;
    crate::sys::make_nonblocking(&writer)?;
    Ok((reader, writer))
}

/// The waiter's life: wait, deliver, again. An error is a poll the kernel
/// refused or a poisoned runtime lock, either of which leaves no way to
/// learn that a fence signalled; its caller ends the process.
pub(crate) fn run_waiter(runtime: Arc<Mutex<Runtime>>, wake: PipeReader) -> Result<(), String> {
    let mut fences = Vec::new();
    let mut polled = Vec::new();
    loop {
        wait_once(&runtime, &wake, &mut fences, &mut polled)?;
    }
}

/// One wait: until a held sync file signals, the earliest bound passes, or
/// the runtime holds a new commit; then the runtime applies or lets go of
/// what it may. `fences` and `polled` are storage the caller reuses.
pub(crate) fn wait_once(
    runtime: &Mutex<Runtime>,
    wake: &PipeReader,
    fences: &mut Vec<Arc<File>>,
    polled: &mut Vec<crate::sys::PollFd>,
) -> Result<(), String> {
    let deadline = runtime
        .lock()
        .map_err(|_| "runtime lock poisoned".to_string())?
        .fence_snapshot(fences);
    polled.clear();
    for file in std::iter::once(crate::sys::PollFd::readable(wake)).chain(
        fences
            .iter()
            .map(|fence| crate::sys::PollFd::readable(fence.as_ref())),
    ) {
        crate::allocation::push_in(&crate::allocation::Alloc::UNLIMITED, polled, file)
            .map_err(|_| "fence poll set allocation refused".to_string())?;
    }
    let timeout = deadline.map_or(-1, |at| {
        let left = at.saturating_duration_since(Instant::now());
        // Rounded up, so a wait never ends just short of its bound.
        i32::try_from(left.as_millis().saturating_add(1)).unwrap_or(i32::MAX)
    });
    crate::sys::poll(polled, timeout)?;
    if polled.first().is_some_and(crate::sys::PollFd::answered) {
        drain(wake)?;
    }
    runtime
        .lock()
        .map_err(|_| "runtime lock poisoned".to_string())?
        .poll_fences(Instant::now());
    Ok(())
}

/// Empty the wake pipe; one wake stands for any number written.
fn drain(mut wake: &PipeReader) -> Result<(), String> {
    let mut scratch = [0u8; 64];
    loop {
        match wake.read(&mut scratch) {
            Ok(0) => return Err("fence waiter wake pipe closed".to_string()),
            Ok(_) => continue,
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(()),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("read fence waiter wake: {error}")),
        }
    }
}
