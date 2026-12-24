//! Whether the forge still wants the check a slot runs. Its endpoint
//! keeps the assignment's stream for a late report and sends nothing
//! over it, so the slot asks as it does for a job its marker names.
use super::*;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::Child;

/// Between two questions, and the longest wait for an answer.
const EVERY: Duration = Duration::from_secs(60);

pub(super) struct Inquiry<'a> {
    suite: &'a [u8; 32],
    transport: &'a [OsString],
    job: Id,
    every: Duration,
    asked: Instant,
    open: Option<(Child, UnixStream)>,
}

impl<'a> Inquiry<'a> {
    pub(super) fn new(suite: &'a [u8; 32], transport: &'a [OsString], job: Id) -> Self {
        Self {
            suite,
            transport,
            job,
            every: EVERY,
            asked: Instant::now(),
            open: None,
        }
    }

    /// Whether the forge says that the job has ended. Never waits: it asks,
    /// and reads the answer in a later call. No answer means no.
    pub(super) fn ended(&mut self) -> bool {
        if let Some((child, _)) = &mut self.open {
            match child.try_wait() {
                Ok(None) if self.asked.elapsed() < self.every => return false,
                Ok(Some(status)) if status.success() => {
                    let answer = self.open.take().map(|(_, input)| Standing::read(input));
                    return matches!(answer, Some(Ok(Standing::Ended)));
                }
                _ => self.close(),
            }
        } else if self.asked.elapsed() >= self.every {
            self.asked = Instant::now();
            self.open = self.ask().ok();
        }
        false
    }

    fn ask(&self) -> Result<(Child, UnixStream), Failure> {
        // A process the transport left behind can hold its output open.
        let (input, output) = UnixStream::pair()?;
        input.set_nonblocking(true)?;
        let output = Stdio::from(OwnedFd::from(output));
        Ok((ask(self.suite, self.transport, self.job, output)?, input))
    }

    fn close(&mut self) {
        if let Some((mut child, _)) = self.open.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Inquiry<'_> {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Ask through `script` until it was answered or given up.
    fn answer(script: &str) -> bool {
        let transport = ["sh", "-c", script].map(OsString::from);
        let mut inquiry = Inquiry::new(&[1; 32], &transport, Id::Sha256([2; 32]));
        inquiry.every = Duration::ZERO;
        assert!(!inquiry.ended());
        assert!(inquiry.open.is_some());
        inquiry.every = Duration::from_secs(5);
        while inquiry.open.is_some() {
            if inquiry.ended() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn only_a_whole_answer_that_the_job_ended_ends_it() {
        assert!(answer("cat >/dev/null; echo ended"));
        for script in [
            "cat >/dev/null; echo running",
            "cat >/dev/null; echo unknown",
            "cat >/dev/null; printf ended",
            "cat >/dev/null; echo ended; echo ended",
            "cat >/dev/null; echo ended; exit 1",
            "cat >/dev/null",
        ] {
            assert!(!answer(script), "{script}");
        }
    }

    #[test]
    fn the_question_names_the_job_as_a_slot_does() {
        let dir = td_fs::TempDir::new("inquiry").unwrap();
        let file = dir.path().join("asked");
        assert!(answer(&format!("cat >'{}'; echo ended", file.display())));
        let mut want = RECONCILE.to_vec();
        want.extend_from_slice(&[1; 32]);
        want.extend_from_slice(&[2; 32]);
        assert_eq!(std::fs::read(file).unwrap(), want);
    }

    #[test]
    fn a_silent_transport_is_given_up_and_asked_again() {
        let transport = ["sleep", "30"].map(OsString::from);
        let mut inquiry = Inquiry::new(&[1; 32], &transport, Id::Sha256([2; 32]));
        assert!(!inquiry.ended() && inquiry.open.is_none());
        inquiry.every = Duration::ZERO;
        assert!(!inquiry.ended() && inquiry.open.is_some());
        let start = Instant::now();
        assert!(!inquiry.ended() && inquiry.open.is_none());
        assert!(!inquiry.ended() && inquiry.open.is_some());
        drop(inquiry);
        assert!(start.elapsed() < Duration::from_secs(20));
    }
}
