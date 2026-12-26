//! Freeze the outgoing copy of a verified message and its envelope.
use crate::{
    admission::work::{Charge, Meter, Stop},
    mime_headers::{self, Scanner, Status},
    ports::{self, BlobReader, Clock, Deadline},
    smtp_data_encode, submission_envelope, transmitted_headers,
};
use td_alloc::{Budget, BudgetString, BudgetVec};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Work(ports::Error),
    Envelope(submission_envelope::Error),
    /// It is not a message that SMTP can carry.
    Headers,
    Capacity,
}
pub(crate) struct Limits {
    pub header_maximum: usize,
    pub recipient_maximum: usize,
    pub maximum: usize,
}
pub(crate) struct Output {
    pub bytes: BudgetVec<u8>,
    pub reverse_path: BudgetString,
    pub recipients: BudgetVec<BudgetString>,
}

fn stop(error: Stop) -> ports::Error {
    if error == Stop::Deadline {
        ports::Error::Deadline
    } else {
        ports::Error::Capacity
    }
}
pub(crate) fn charge(clock: &dyn Clock, meter: &mut Meter, value: Charge) -> Result<(), Error> {
    let now = clock.sample().map_err(Error::Work)?.monotonic;
    meter
        .charge(now, value)
        .map_err(|error| Error::Work(stop(error)))
}
pub(crate) fn freeze(
    memory: &Budget,
    reader: &mut dyn BlobReader,
    identity: &str,
    limits: Limits,
    clock: &dyn Clock,
    meter: &mut Meter,
) -> Result<Output, Error> {
    let Limits {
        header_maximum,
        recipient_maximum,
        maximum,
    } = limits;
    let length = reader.len();
    if header_maximum > crate::limits::MIB
        || header_maximum == 0
        || length > maximum as u64
        || maximum > crate::limits::MAX_MESSAGE_BYTES
    {
        return Err(Error::Capacity);
    }
    let ceiling = length.min(header_maximum as u64 + 2) as usize;
    let mut headers =
        td_alloc::BudgetVec::filled(memory, ceiling, 0u8).map_err(|_| Error::Capacity)?;
    let mut scanner = Scanner::new(0, header_maximum as u64);
    let mut filled = 0;
    let mut consumed = 0;
    let mut needs_input = true;
    let end = loop {
        charge(clock, meter, Charge::default())?;
        if needs_input {
            let count = ceiling.saturating_sub(filled).min(4096);
            if count == 0 {
                return Err(Error::Headers);
            }
            charge(
                clock,
                meter,
                Charge {
                    io_bytes: count as u64,
                    records: 1,
                    ..Charge::default()
                },
            )?;
            let target = headers
                .get_mut(filled..filled + count)
                .ok_or(Error::Headers)?;
            let read = reader.read_at(filled as u64, target).map_err(Error::Work)?;
            if read == 0 || read > count {
                return Err(Error::Work(ports::Error::Corrupt));
            }
            filled += read;
            needs_input = false;
        }
        let now = clock.sample().map_err(Error::Work)?.monotonic;
        let available = headers.get(consumed..filled).ok_or(Error::Headers)?;
        let progress = scanner
            .poll(available, filled as u64 == length, now, meter)
            .map_err(|error| match error {
                mime_headers::Error::Work(error) => Error::Work(stop(error)),
                _ => Error::Headers,
            })?;
        if progress.consumed > available.len() {
            return Err(Error::Headers);
        }
        consumed += progress.consumed;
        match progress.status {
            Status::Complete(end) => break end,
            Status::NeedInput => {
                if consumed != filled || filled as u64 == length {
                    return Err(Error::Headers);
                }
                needs_input = true;
            }
            Status::Field(_) | Status::Yield => (),
        }
    };
    let body_start = usize::try_from(end.body_start).map_err(|_| Error::Headers)?;
    let headers = headers.get(..body_start).ok_or(Error::Headers)?;
    charge(
        clock,
        meter,
        Charge {
            io_bytes: headers.len() as u64,
            records: 1,
            ..Charge::default()
        },
    )?;
    if !headers.is_ascii() {
        return Err(Error::Headers);
    }
    let deadline =
        Deadline::after(ports::Tick(0), meter.deadline().tick().0).map_err(Error::Work)?;
    let envelope = submission_envelope::derive(
        memory,
        headers,
        identity,
        recipient_maximum,
        deadline,
        clock,
        meter,
    )
    .map_err(Error::Envelope)?;
    let reverse_path =
        BudgetString::copy(memory, envelope.mail_from()).map_err(|_| Error::Capacity)?;
    let mut recipients = td_alloc::BudgetVec::with_capacity(memory, envelope.recipients().len())
        .map_err(|_| Error::Capacity)?;
    for address in envelope.recipients() {
        charge(
            clock,
            meter,
            Charge {
                io_bytes: address.len() as u64,
                records: 1,
                ..Charge::default()
            },
        )?;
        recipients
            .push_within_capacity(BudgetString::copy(memory, address).map_err(|_| Error::Capacity)?)
            .map_err(|_| Error::Capacity)?;
    }
    // Redaction can only remove bytes. Read the body directly into
    // the remaining space and expose only the initialized message.
    let size = usize::try_from(length).map_err(|_| Error::Capacity)?;
    let mut bytes = td_alloc::BudgetVec::filled(memory, size, 0u8).map_err(|_| Error::Capacity)?;
    let mut written = 0usize;
    transmitted_headers::write(headers, clock, deadline, meter, |chunk| {
        let next = written
            .checked_add(chunk.len())
            .ok_or(ports::Error::Capacity)?;
        bytes
            .get_mut(written..next)
            .ok_or(ports::Error::Capacity)?
            .copy_from_slice(chunk);
        written = next;
        Ok(())
    })
    .map_err(Error::Work)?;
    let mut offset = end.body_start;
    while offset < length {
        let count = (length - offset).min(4096) as usize;
        charge(
            clock,
            meter,
            Charge {
                io_bytes: count as u64,
                output_bytes: count as u64,
                records: 1,
                ..Charge::default()
            },
        )?;
        let target = bytes
            .get_mut(written..)
            .and_then(|tail| tail.get_mut(..count))
            .ok_or(Error::Work(ports::Error::Corrupt))?;
        let read = reader.read_at(offset, target).map_err(Error::Work)?;
        if read == 0 || read > count {
            return Err(Error::Work(ports::Error::Corrupt));
        }
        written += read;
        offset += read as u64;
    }
    bytes.truncate(written);
    // The smart host would never get it, and its sender would hear of that
    // only after days.
    if !smtp_data_encode::sendable(bytes.as_slice()) {
        return Err(Error::Headers);
    }
    charge(clock, meter, Charge::default())?;
    Ok(Output {
        bytes,
        reverse_path,
        recipients,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;
    use crate::ports::{Tick, Time};
    fn freeze(
        reader: &mut dyn BlobReader,
        identity: &str,
        header_maximum: usize,
        recipient_maximum: usize,
        maximum: usize,
        clock: &dyn Clock,
        meter: &mut Meter,
    ) -> Result<Output, Error> {
        super::freeze(
            &Budget::new(36 << 20).unwrap(),
            reader,
            identity,
            Limits {
                header_maximum,
                recipient_maximum,
                maximum,
            },
            clock,
            meter,
        )
    }
    struct Now;
    impl Clock for Now {
        fn sample(&self) -> Result<Time, ports::Error> {
            Ok(Time {
                utc_ms: 0,
                monotonic: Tick(1),
            })
        }
    }
    struct Source<'a> {
        bytes: &'a [u8],
        step: usize,
        fail_at: Option<u64>,
    }
    impl BlobReader for Source<'_> {
        fn len(&self) -> u64 {
            self.bytes.len() as u64
        }
        fn read_at(&mut self, offset: u64, out: &mut [u8]) -> Result<usize, ports::Error> {
            if self.fail_at.is_some_and(|position| offset >= position) {
                return Err(ports::Error::Corrupt);
            }
            let source = self
                .bytes
                .get(offset as usize..)
                .ok_or(ports::Error::Invalid)?;
            let count = source.len().min(out.len()).min(self.step);
            out[..count].copy_from_slice(&source[..count]);
            Ok(count)
        }
    }
    fn meter() -> Meter {
        Meter::new(
            Deadline::after(Tick(0), 100).unwrap(),
            Charge {
                io_bytes: 16_000_000,
                records: 100_000,
                output_bytes: 16_000_000,
                ..Charge::default()
            },
        )
    }
    fn run(bytes: &[u8], step: usize) -> Result<Output, Error> {
        freeze(
            &mut Source {
                bytes,
                step,
                fail_at: None,
            },
            "main@example.test",
            262144,
            100,
            1024 * 1024,
            &Now,
            &mut meter(),
        )
    }
    #[test]
    fn fragmented_reads_preserve_body_and_strip_blind_fields() {
        let headers = b"From: main@example.test\r\nTo: one@example.test\r\nBcc: hidden@example.test,\r\n one@EXAMPLE.test\r\nResent-Bcc: other@example.test\r\nX-Keep: yes\r\n\r\n";
        let body = b"Bcc: body bytes stay\r\n\xff\r\n";
        let input = [headers.as_slice(), body].concat();
        for step in [1, 2, 7, 4096] {
            let output = run(&input, step).unwrap();
            assert_eq!(output.reverse_path, "main@example.test");
            assert_eq!(
                output.recipients.as_slice(),
                ["one@example.test", "hidden@example.test"]
            );
            assert_eq!(
                output.bytes.as_slice(),
                [
                    b"From: main@example.test\r\nTo: one@example.test\r\nX-Keep: yes\r\n\r\n"
                        .as_slice(),
                    body
                ]
                .concat()
            );
        }
        let mut large = input[..input.len() - body.len()].to_vec();
        let lines = [[b'x'; 98].as_slice(), b"\r\n"].concat().repeat(120);
        large.extend(&lines);
        assert!(run(&large, 127).unwrap().bytes.ends_with(&lines));
    }
    #[test]
    fn a_body_that_smtp_cannot_carry_is_refused_at_once() {
        let long = "x".repeat(999);
        for (body, fits) in [
            ("", true),
            ("a\r\n.\r\n", true),
            (&long[1..], false),
            (&format!("{}\r\n", &long[1..]), true),
            (&format!("{long}\r\n"), false),
            ("no end", false),
            ("a\nb\r\n", false),
            ("a\rb\r\n", false),
            ("a\0b\r\n", false),
        ] {
            let whole = format!("From: main@example.test\r\nTo: one@example.test\r\n\r\n{body}");
            match run(whole.as_bytes(), 4096) {
                Ok(_) => assert!(fits, "{body:?}"),
                Err(Error::Headers) => assert!(!fits, "{body:?}"),
                Err(error) => panic!("{error:?}"),
            }
        }
    }
    #[test]
    fn eight_bit_body_does_not_authorize_utf8_headers() {
        let prefix = "From: main@example.test\r\nTo: one@example.test\r\n";
        for step in [1, 7, 4096] {
            let headers = format!("{prefix}Subject: café\r\n\r\nASCII body\r\n");
            assert!(matches!(run(headers.as_bytes(), step), Err(Error::Headers)));
            let body = format!("{prefix}Subject: ASCII\r\n\r\ncafé\r\n");
            assert_eq!(
                run(body.as_bytes(), step).unwrap().bytes.as_slice(),
                body.as_bytes()
            );
        }
    }
    #[test]
    fn identity_headers_work_size_and_source_failures_refuse() {
        let input = b"From: main@example.test\r\nTo: one@example.test\r\n\r\nbody\r\n";
        assert!(matches!(
            run(
                b"From: other@example.test\r\nTo: one@example.test\r\n\r\n",
                4096
            ),
            Err(Error::Envelope(submission_envelope::Error::ForbiddenFrom))
        ));
        for bytes in [
            b"From: main@example.test".as_slice(),
            b"From: main@example.test\nTo: one@example.test\n\nbody",
        ] {
            assert!(run(bytes, 4096).is_err());
        }
        let source = || Source {
            bytes: input,
            step: 4096,
            fail_at: None,
        };
        assert!(freeze(
            &mut source(),
            "main@example.test",
            10,
            100,
            1024,
            &Now,
            &mut meter()
        )
        .is_err());
        assert!(matches!(
            freeze(
                &mut source(),
                "main@example.test",
                100,
                100,
                10,
                &Now,
                &mut meter()
            ),
            Err(Error::Capacity)
        ));
        let mut exhausted = Meter::new(Deadline::after(Tick(0), 100).unwrap(), Charge::default());
        assert!(matches!(
            freeze(
                &mut source(),
                "main@example.test",
                100,
                100,
                1024,
                &Now,
                &mut exhausted
            ),
            Err(Error::Work(ports::Error::Capacity))
        ));
        let mut expired = Meter::new(Deadline::after(Tick(0), 1).unwrap(), Charge::default());
        assert!(matches!(
            freeze(
                &mut source(),
                "main@example.test",
                100,
                100,
                1024,
                &Now,
                &mut expired
            ),
            Err(Error::Work(ports::Error::Deadline))
        ));
        let mut failed = Source {
            fail_at: Some(0),
            ..source()
        };
        assert!(matches!(
            freeze(
                &mut failed,
                "main@example.test",
                100,
                100,
                1024,
                &Now,
                &mut meter()
            ),
            Err(Error::Work(ports::Error::Corrupt))
        ));
    }

    #[test]
    fn refusal_releases_all_header_envelope_and_output_storage() {
        let bytes =
            b"From: main@example.test\r\nTo: a@example.test\r\nBcc: b@example.test\r\n\r\npayload\r\n";
        let run = |memory: &Budget| {
            super::freeze(
                memory,
                &mut Source {
                    bytes,
                    step: 7,
                    fail_at: None,
                },
                "main@example.test",
                Limits {
                    header_maximum: 1024,
                    recipient_maximum: 100,
                    maximum: 2048,
                },
                &Now,
                &mut meter(),
            )
        };
        for attempts in 0..=8 {
            let memory = Budget::with_reservation_limit(1 << 20, attempts).unwrap();
            let result = run(&memory);
            if attempts < 8 {
                assert!(matches!(
                    result,
                    Err(Error::Capacity
                        | Error::Envelope(submission_envelope::Error::Policy(
                            ports::Error::Capacity
                        )))
                ));
            } else {
                let output = result.unwrap();
                assert_eq!(
                    output.recipients.as_slice(),
                    ["a@example.test", "b@example.test"]
                );
                assert!(output.bytes.ends_with(b"\r\n\r\npayload\r\n"));
            }
            assert_eq!(memory.used(), Budget::metadata_bytes());
        }
        let memory = Budget::new(1 << 20).unwrap();
        assert_eq!(run(&memory).unwrap().reverse_path, "main@example.test");
        assert_eq!(memory.used(), Budget::metadata_bytes());
    }
}
