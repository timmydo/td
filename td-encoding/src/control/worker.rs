//! Bounded, single-request control connections. The caller owns I/O.

use super::{frame_into, ErrorCode, OwnedFrame, Refusal, MAX_REFUSAL};

pub const IO_BYTES: usize = 16 * 1024;
pub const REFUSAL_BYTES: usize = 4 + MAX_REFUSAL;

/// One nonblocking operation. An interrupted call retries on another turn.
#[derive(Debug, Eq, PartialEq)]
pub enum Attempt {
    Count(usize),
    Retry,
    Failed,
}

enum Frame {
    Reply(OwnedFrame),
    Refused {
        bytes: [u8; REFUSAL_BYTES],
        len: usize,
    },
    Closed,
}

/// A vectored reply or an inline refusal, with a single byte cursor.
pub struct Output {
    frame: Frame,
    sent: usize,
}

impl Output {
    pub fn reply(reply: OwnedFrame) -> Self {
        Self {
            frame: Frame::Reply(reply),
            sent: 0,
        }
    }

    pub fn refusal<E: ErrorCode>(refusal: Refusal<E>) -> super::Result<Self> {
        let mut line = [0; MAX_REFUSAL];
        let payload = refusal.response_into(&mut line)?;
        let mut bytes = [0; REFUSAL_BYTES];
        let len = frame_into(payload.as_bytes(), &mut bytes)?.len();
        Ok(Self {
            frame: Frame::Refused { bytes, len },
            sent: 0,
        })
    }

    /// Offer at most IO_BYTES once. Return true only while another turn
    /// is needed. Completion and failure both end this one-shot connection.
    pub fn write_with(&mut self, write: impl FnOnce(&[u8], &[u8]) -> Attempt) -> bool {
        let (head, body) = match &self.frame {
            Frame::Reply(reply) => (reply.header().as_slice(), reply.payload()),
            Frame::Refused { bytes, len } => ([].as_slice(), bytes.get(..*len).unwrap_or_default()),
            Frame::Closed => return false,
        };
        let remaining = (head.len() + body.len()).saturating_sub(self.sent);
        let suffix = head.get(self.sent..).unwrap_or_default();
        let body = body
            .get(self.sent.saturating_sub(head.len())..)
            .unwrap_or_default();
        let take = body.len().min(IO_BYTES.saturating_sub(suffix.len()));
        let part = body.get(..take).unwrap_or_default();
        match write(suffix, part) {
            Attempt::Retry => return true,
            Attempt::Count(n) if n > 0 && n <= suffix.len() + part.len() => {
                self.sent += n;
                if n < remaining {
                    return true;
                }
            }
            _ => {}
        }
        self.frame = Frame::Closed;
        false
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::control::{Error, MAX_FRAME};

    fn output(payload: Vec<u8>) -> Output {
        let no = td_alloc::Alloc::new(0);
        Output::reply(OwnedFrame::take_in(&no, payload).unwrap())
    }

    #[test]
    fn retry_never_skips_a_byte_and_each_turn_has_one_budget() {
        let mut reply = output(vec![7; MAX_FRAME]);
        let mut bytes = Vec::new();
        let mut turns = 0;
        loop {
            assert!(reply.write_with(|_, _| Attempt::Retry));
            let pending = reply.write_with(|head, body| {
                turns += 1;
                assert!(head.len() + body.len() <= IO_BYTES);
                bytes.extend_from_slice(head);
                bytes.extend_from_slice(body);
                Attempt::Count(head.len() + body.len())
            });
            if !pending {
                break;
            }
        }
        assert_eq!(turns, 65);
        assert_eq!(
            bytes.get(..4),
            Some((MAX_FRAME as u32).to_be_bytes().as_slice())
        );
        assert_eq!(bytes.get(4..).unwrap(), vec![7; MAX_FRAME]);
        assert!(!reply.write_with(|_, _| panic!("already complete")));
    }

    #[test]
    fn invalid_progress_closes_without_another_write() {
        for attempt in [
            Attempt::Count(0),
            Attempt::Count(IO_BYTES + 1),
            Attempt::Failed,
        ] {
            let mut reply = output(vec![42; IO_BYTES * 2]);
            assert!(!reply.write_with(|_, _| attempt));
            assert!(!reply.write_with(|_, _| panic!("already closed")));
        }
    }

    #[test]
    fn a_refusal_resumes_one_byte_at_a_time() {
        let refusal = Refusal {
            id: u64::MAX,
            error: Error::Limit,
        };
        let mut out = Output::refusal(refusal).unwrap();
        let mut bytes = Vec::new();
        while out.write_with(|head, body| {
            assert!(head.is_empty());
            bytes.push(*body.first().unwrap());
            Attempt::Count(1)
        }) {}
        let mut expected = [0; REFUSAL_BYTES];
        assert_eq!(
            bytes,
            frame_into(refusal.response().as_bytes(), &mut expected).unwrap()
        );
    }
}
