//! Bounded, single-request control connections. The caller owns I/O.

use super::{
    frame_into, Decoder, Error, ErrorCode, OwnedFrame, Parse, Refusal, MAX_FRAME, MAX_REFUSAL,
};
use td_std::vec::Vec;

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

/// The host polls an outstanding job without blocking.
pub enum Response {
    Pending,
    Ready(OwnedFrame),
    Abandoned,
}

enum Phase<W> {
    Reading(Decoder),
    Waiting(W),
    Writing(Output),
    Closed,
}

/// A single request and its reply. W is the caller's response handle.
pub struct Session<W>(Phase<W>);

impl<W> Default for Session<W> {
    fn default() -> Self {
        Self(Phase::Reading(Decoder::default()))
    }
}

impl<W> Session<W> {
    /// Call once per live turn, after checking the connection deadline.
    /// Reading consumes the I/O allowance even if it queues a refusal.
    /// A ready response may write immediately. False ends the session.
    pub fn step<R: Parse>(
        &mut self,
        scratch: &mut [u8; IO_BYTES],
        read: impl FnOnce(&mut [u8]) -> Attempt,
        provide: impl FnOnce(usize) -> Option<Vec<u8>>,
        submit: impl FnOnce(R) -> Option<W>,
        poll: impl FnOnce(&mut W) -> Response,
        write: impl FnOnce(&[u8], &[u8]) -> Attempt,
    ) -> bool {
        match &mut self.0 {
            Phase::Reading(decoder) => {
                let count = match read(scratch) {
                    Attempt::Retry => return true,
                    Attempt::Count(0) => {
                        return self.refuse(Refusal {
                            id: 0,
                            error: Error::Protocol,
                        })
                    }
                    Attempt::Count(count) => count,
                    Attempt::Failed => return self.close(),
                };
                let Some(bytes) = scratch.get(..count) else {
                    return self.close();
                };
                if let Err(error) = decoder.push_with(bytes, |size| {
                    provide(size).filter(|bytes| bytes.capacity() <= MAX_FRAME)
                }) {
                    return self.refuse(Refusal { id: 0, error });
                }
                if decoder.payload().is_none() {
                    return true;
                }
                let payload = match core::mem::take(decoder).finish() {
                    Ok(payload) => payload,
                    Err(error) => return self.refuse(Refusal { id: 0, error }),
                };
                let request = match R::parse_owned(payload) {
                    Ok(request) => request,
                    Err(refusal) => return self.refuse(refusal),
                };
                let Some(wait) = submit(request) else {
                    return self.close();
                };
                self.0 = Phase::Waiting(wait);
                return true;
            }
            Phase::Waiting(wait) => match poll(wait) {
                Response::Pending => return true,
                Response::Abandoned => return self.close(),
                Response::Ready(frame) => self.0 = Phase::Writing(Output::reply(frame)),
            },
            Phase::Writing(_) => {}
            Phase::Closed => return false,
        }
        if let Phase::Writing(out) = &mut self.0 {
            if out.write_with(write) {
                return true;
            }
        }
        self.close()
    }

    fn close(&mut self) -> bool {
        self.0 = Phase::Closed;
        false
    }

    fn refuse<E: ErrorCode>(&mut self, refusal: Refusal<E>) -> bool {
        // Drop any partial input before preparing the inline reply.
        self.0 = Phase::Closed;
        let Ok(output) = Output::refusal(refusal) else {
            return false;
        };
        self.0 = Phase::Writing(output);
        true
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    struct Request;

    impl Parse for Request {
        type Error = Error;
        fn parse(bytes: &[u8]) -> Result<Self, Refusal> {
            if bytes == b"q" {
                Ok(Self)
            } else {
                Err(Refusal {
                    id: 42,
                    error: Error::Protocol,
                })
            }
        }
    }

    #[test]
    fn a_read_never_writes_or_submits_a_refusal_and_never_restarts() {
        let mut scratch = [0; IO_BYTES];
        for (wire, id) in [
            (&b""[..], 0),
            (&b"\0\0\0\x01x"[..], 42),
            (&b"\0\0\0\x01qq"[..], 0),
        ] {
            let mut session = Session::<()>::default();
            for turn in 0..3 {
                let mut written = Vec::new();
                let pending = session.step::<Request>(
                    &mut scratch,
                    |buf| {
                        assert_eq!(turn, 0);
                        buf.get_mut(..wire.len()).unwrap().copy_from_slice(wire);
                        Attempt::Count(wire.len())
                    },
                    |size| Some(vec![0; size]),
                    |_| panic!("submitted"),
                    |_| panic!("polled"),
                    |h, b| {
                        written.extend_from_slice(h);
                        written.extend_from_slice(b);
                        Attempt::Count(h.len() + b.len())
                    },
                );
                assert_eq!(pending, turn == 0);
                if turn == 1 {
                    let mut buf = [0; REFUSAL_BYTES];
                    let refusal = Refusal {
                        id,
                        error: Error::Protocol,
                    };
                    assert_eq!(
                        written,
                        frame_into(refusal.response().as_bytes(), &mut buf).unwrap()
                    );
                } else {
                    assert!(written.is_empty());
                }
            }
        }
    }

    #[test]
    fn a_ready_reply_writes_in_the_poll_turn_and_drops_the_waiter() {
        struct Wait<'a>(&'a core::cell::Cell<bool>);
        impl Drop for Wait<'_> {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        let dropped = core::cell::Cell::new(false);
        let mut session = Session::default();
        let mut scratch = [0; IO_BYTES];
        let mut writes = 0;
        for turn in 0..4 {
            let pending = session.step::<Request>(
                &mut scratch,
                |buf| {
                    assert_eq!(turn, 0);
                    buf.get_mut(..5).unwrap().copy_from_slice(b"\0\0\0\x01q");
                    Attempt::Count(5)
                },
                |size| Some(vec![0; size]),
                |_| Some(Wait(&dropped)),
                |_| {
                    assert!(!dropped.get());
                    if turn == 1 {
                        Response::Pending
                    } else {
                        let no = td_alloc::Alloc::new(0);
                        Response::Ready(OwnedFrame::take_in(&no, vec![7]).unwrap())
                    }
                },
                |head, body| {
                    assert_eq!(turn, 2);
                    assert!(dropped.get());
                    assert_eq!(head, 1u32.to_be_bytes());
                    assert_eq!(body, [7]);
                    writes += 1;
                    Attempt::Count(5)
                },
            );
            assert_eq!(pending, turn < 2);
        }
        assert_eq!(writes, 1);
    }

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
