//! One metered DATA filter for resident SMTP messages.
use crate::{
    admission::work::{Charge, Meter, Stop},
    ids::EmailId,
    limits::MIB,
    ports::{self, Clock, Deadline, Tick},
    receiving_headers as headers,
    receiving_input::Message,
    sender_authentication::Results,
};

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Error {
    Input(ports::Error),
    Capacity,
    Integrity,
    HeaderLimit,
}

/// The message as it is stored, with what finds its thread.
pub(crate) struct Content {
    pub bytes: Vec<u8>,
    /// Message-IDs that name an earlier message of the thread, best first,
    /// then the message's own.
    pub anchors: Vec<String>,
    /// Empty when the message has none.
    pub message_id: String,
}

/// Put the trace before `message` and drop the fields it must not bring.
/// The result has at most `maximum` bytes.
pub(crate) fn content(
    admission: &td_alloc::Alloc,
    maximum: usize,
    message: &Message<'_>,
    email: EmailId,
    clock: &dyn Clock,
    meter: &mut Meter,
    results: Option<&Results>,
) -> Result<Content, Error> {
    let maximum = maximum.min(32 * MIB);
    let allowance = headers::allowance(message.hostname, results).map_err(Error::Input)?;
    if message.header_bytes == 0
        || message.header_bytes > MIB
        || message.header_bytes > maximum
        || message.bytes.len() > maximum.checked_sub(allowance).ok_or(Error::Capacity)?
    {
        return Err(Error::Capacity);
    }
    // Prepay bounded metadata validation, encoding, copies and trace scratch.
    charge(
        clock,
        meter,
        4 * crate::format::MAX_VALUE_BYTES,
        2 * crate::format::MAX_VALUE_BYTES + allowance,
    )?;
    message.validate_receipt().map_err(|_| Error::Integrity)?;
    let trace = headers::trace(
        admission,
        &message.receipt,
        message.hostname,
        message.extended,
        email,
        message.received_at,
        results,
    )
    .map_err(Error::Input)?;
    let mut last = clock.sample().map_err(Error::Input)?.monotonic;
    let deadline = Deadline::after(Tick(0), meter.deadline().tick().0).map_err(Error::Input)?;
    let mut work = headers::Work {
        clock,
        deadline,
        meter,
        last: &mut last,
    };
    // Filtering only removes input; allowance includes trace and separator.
    let limit = message
        .bytes
        .len()
        .checked_add(allowance)
        .filter(|size| *size <= maximum)
        .ok_or(Error::Capacity)?;
    let mut bytes = td_alloc::with_capacity_in(admission, limit).map_err(|_| Error::Capacity)?;
    let append = |part: &[u8]| {
        if bytes
            .len()
            .checked_add(part.len())
            .is_none_or(|size| size > limit)
        {
            return Err(ports::Error::Capacity);
        }
        bytes.extend_from_slice(part);
        Ok(())
    };
    let header = filter(message, trace.as_bytes(), append, &mut work)?;
    let (anchors, message_id) = header
        .thread_identifiers(admission, &mut work)
        .map_err(Error::Input)?;
    charge(clock, work.meter, 0, 0)?;
    Ok(Content {
        bytes,
        anchors,
        message_id,
    })
}

fn charge(clock: &dyn Clock, meter: &mut Meter, bytes: usize, output: usize) -> Result<(), Error> {
    meter
        .charge(
            clock.sample().map_err(Error::Input)?.monotonic,
            Charge {
                io_bytes: bytes as u64,
                output_bytes: output as u64,
                records: 1,
                ..Charge::default()
            },
        )
        .map_err(body_work_error)
}

/// Copy one complete message through `append`: the trace, the header fields
/// this server keeps, then the body with its line endings checked.
pub(crate) fn filter<'a>(
    message: &Message<'a>,
    trace: &[u8],
    mut append: impl FnMut(&[u8]) -> Result<(), ports::Error>,
    work: &mut headers::Work<'_>,
) -> Result<headers::Headers<'a>, Error> {
    let mut header = headers::Headers::resident(message.bytes, message.header_bytes);
    let mut remaining = message.bytes;
    let mut cr = false;
    while !remaining.is_empty() && !header.complete() {
        let window = remaining
            .get(..remaining.len().min(1000))
            .ok_or(Error::Integrity)?;
        work.meter
            .charge(
                work.clock.sample().map_err(Error::Input)?.monotonic,
                Charge {
                    io_bytes: window.len() as u64,
                    records: 1,
                    ..Default::default()
                },
            )
            .map_err(body_work_error)?;
        let length = data_chunk(window, &mut cr)?;
        let line = remaining.get(..length).ok_or(Error::Integrity)?;
        remaining = remaining.get(length..).ok_or(Error::Integrity)?;
        if remaining.is_empty() && !line.ends_with(b"\n") {
            return Err(Error::Input(ports::Error::Invalid));
        }
        if header.push(line, false, work).map_err(header_error)? {
            header
                .write_filtered(trace, message.hostname, &mut append, work)
                .map_err(header_error)?;
        }
    }
    if !header.complete() {
        if !header.push(&[], true, work).map_err(header_error)? {
            return Err(Error::Integrity);
        }
        header
            .write_filtered(trace, message.hostname, &mut append, work)
            .map_err(header_error)?;
    }
    copy_body(remaining, cr, &mut append, work)?;
    Ok(header)
}
// Validate only one bounded chunk, preserving CRLF state across chunks.
fn data_chunk(window: &[u8], cr: &mut bool) -> Result<usize, Error> {
    for (index, &byte) in window.iter().enumerate() {
        if (*cr && byte != b'\n') || (!*cr && byte == b'\n') || byte == 0 {
            return Err(Error::Input(ports::Error::Invalid));
        }
        *cr = byte == b'\r';
        if byte == b'\n' {
            return Ok(index + 1);
        }
    }
    Ok(window.len())
}
// Charge each line fragment, sampling deadlines once per bounded turn.
fn copy_body(
    mut remaining: &[u8],
    mut cr: bool,
    append: &mut impl FnMut(&[u8]) -> Result<(), ports::Error>,
    work: &mut headers::Work<'_>,
) -> Result<(), Error> {
    const TURN_BYTES: usize = 64 * 1024;
    while !remaining.is_empty() {
        let now = work.tick().map_err(Error::Input)?;
        let mut consumed = 0;
        while !remaining.is_empty() && consumed < TURN_BYTES {
            let window = remaining
                .get(..remaining.len().min(1000))
                .ok_or(Error::Integrity)?;
            work.meter
                .charge(
                    now,
                    Charge {
                        io_bytes: window.len() as u64,
                        records: 1,
                        ..Charge::default()
                    },
                )
                .map_err(body_work_error)?;
            let length = data_chunk(window, &mut cr)?;
            let line = remaining.get(..length).ok_or(Error::Integrity)?;
            if length == remaining.len() && !line.ends_with(b"\n") {
                return Err(Error::Input(ports::Error::Invalid));
            }
            work.meter
                .charge(
                    now,
                    Charge {
                        io_bytes: line.len() as u64,
                        output_bytes: line.len() as u64,
                        ..Charge::default()
                    },
                )
                .map_err(body_work_error)?;
            append(line).map_err(Error::Input)?;
            remaining = remaining.get(length..).ok_or(Error::Integrity)?;
            consumed += length;
        }
    }
    work.tick().map_err(Error::Input)?;
    Ok(())
}
fn body_work_error(error: Stop) -> Error {
    Error::Input(if error == Stop::Deadline {
        ports::Error::Deadline
    } else {
        ports::Error::Capacity
    })
}

fn header_error(error: headers::HeaderError) -> Error {
    match error {
        headers::HeaderError::HeaderLimit => Error::HeaderLimit,
        headers::HeaderError::Work(error) => Error::Input(error),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::ports::Time;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct CountingClock(AtomicU64);
    impl Clock for CountingClock {
        fn sample(&self) -> Result<Time, ports::Error> {
            Ok(Time {
                utc_ms: 0,
                monotonic: Tick(self.0.fetch_add(1, Ordering::Relaxed) + 1),
            })
        }
    }
    fn capacity() -> Charge {
        Charge {
            io_bytes: 256 * 1024 * 1024,
            output_bytes: 4 * 1024 * 1024,
            records: 1024 * 1024,
            unlinks: 0,
        }
    }
    fn run(
        body: &[u8],
        clock: &CountingClock,
        deadline: u64,
        capacity: Charge,
    ) -> (Result<(), Error>, Vec<u8>, Meter) {
        let deadline = Deadline::after(Tick(0), deadline).unwrap();
        let mut meter = Meter::new(deadline, capacity);
        let mut last = Tick(0);
        let mut output = Vec::new();
        let result = copy_body(
            body,
            false,
            &mut |part| {
                output.extend_from_slice(part);
                Ok(())
            },
            &mut headers::Work {
                clock,
                deadline,
                meter: &mut meter,
                last: &mut last,
            },
        );
        (result, output, meter)
    }
    #[test]
    fn body_turns_preserve_bytes_and_original_line_charges() {
        let body = b"short line\r\n".repeat(100_000);
        let clock = CountingClock(AtomicU64::new(0));
        let (result, output, meter) = run(&body, &clock, 100, capacity());
        assert_eq!(result, Ok(()));
        assert_eq!(output, body);
        let mut remaining = body.len();
        let scan_bytes: usize = body
            .split_inclusive(|b| *b == b'\n')
            .map(|line| {
                let scanned = remaining.min(1000);
                remaining -= line.len();
                scanned
            })
            .sum();
        assert_eq!(
            meter.remaining().io_bytes,
            capacity().io_bytes - (scan_bytes + body.len()) as u64
        );
        assert_eq!(
            meter.remaining().output_bytes,
            capacity().output_bytes - body.len() as u64
        );
        assert_eq!(meter.remaining().records, capacity().records - 100_000);
        assert!(clock.0.load(Ordering::Relaxed) < 32);
    }
    #[test]
    fn body_turns_keep_crlf_validation() {
        for body in [
            b"bare\n".to_vec(),
            b"unfinished\r".to_vec(),
            b"embedded\rCR\r\n".to_vec(),
            b"nul\0\r\n".to_vec(),
        ] {
            assert_eq!(
                run(&body, &CountingClock(AtomicU64::new(0)), 100, capacity()).0,
                Err(Error::Input(ports::Error::Invalid))
            );
        }
        let line = [vec![b'x'; 998], b"\r\n".to_vec()].concat();
        let mut body = line.repeat(70);
        let (result, output, _) = run(&body, &CountingClock(AtomicU64::new(0)), 100, capacity());
        assert_eq!(result, Ok(()));
        assert_eq!(output, body);
        body.extend_from_slice(b"bare\n");
        assert_eq!(
            run(&body, &CountingClock(AtomicU64::new(0)), 100, capacity()).0,
            Err(Error::Input(ports::Error::Invalid))
        );
    }
    #[test]
    fn long_body_lines_preserve_bytes_and_validate_chunk_edges() {
        for length in [998, 999, 1000, 1001, 1999, 2000, 65535, 65536, 1_048_576] {
            let mut body = vec![b'x'; length];
            body.extend_from_slice(b".\r\n..dot\r\n");
            let (result, output, _) =
                run(&body, &CountingClock(AtomicU64::new(0)), 100, capacity());
            assert_eq!(result, Ok(()));
            assert_eq!(output, body);
            for tail in [b"\r".as_slice(), b"\n", b"\rX", b"\0\r\n", b"unterminated"] {
                let mut broken = vec![b'x'; length];
                broken.extend_from_slice(tail);
                assert_eq!(
                    run(&broken, &CountingClock(AtomicU64::new(0)), 100, capacity()).0,
                    Err(Error::Input(ports::Error::Invalid))
                );
            }
        }
    }
    #[test]
    fn body_turns_precharge_and_check_deadline_before_next_turn_and_return() {
        for exhausted in [
            Charge {
                io_bytes: 0,
                ..capacity()
            },
            Charge {
                output_bytes: 0,
                ..capacity()
            },
            Charge {
                records: 0,
                ..capacity()
            },
        ] {
            let (result, output, meter) = run(
                b"body\r\n",
                &CountingClock(AtomicU64::new(0)),
                100,
                exhausted,
            );
            assert_eq!(result, Err(Error::Input(ports::Error::Capacity)));
            assert!(output.is_empty());
            assert!(meter.stopped().is_some());
        }
        let body = b"body\r\n".repeat(30_000);
        let (result, output, _) = run(&body, &CountingClock(AtomicU64::new(0)), 2, capacity());
        assert_eq!(result, Err(Error::Input(ports::Error::Deadline)));
        assert!((65536..66536).contains(&output.len()));
        assert_eq!(
            run(
                b"body\r\n",
                &CountingClock(AtomicU64::new(0)),
                2,
                capacity()
            )
            .0,
            Err(Error::Input(ports::Error::Deadline))
        );
    }
}
