//! Read one upload body within the limits its request was admitted with.
use crate::{
    admission::{
        timers,
        work::{Charge, Meter, Stop},
        WorkLimits,
    },
    http_request::{BodyReader, Framing, QUANTUM},
    https_exchange::Sender,
    https_upload::Request,
    ports::{Clock, Deadline, Error, IoProgress},
    smtp_receiving::Control,
};
use std::time::Duration;

pub(crate) struct Plan {
    reader: BodyReader,
    pub(crate) maximum: u64,
    pub(crate) body_deadline: Deadline,
}
impl Plan {
    pub(crate) fn start(
        request: &Request<'_>,
        clock: &dyn Clock,
        control: &Control,
        work: &WorkLimits,
        maximum: u64,
    ) -> Result<(Self, Meter), Error> {
        if request.content_type.len() > 1024 {
            return Err(Error::Capacity);
        }
        if request.content_type.is_empty()
            || !request
                .content_type
                .bytes()
                .all(|b| b == b'\t' || (32..=126).contains(&b))
        {
            return Err(Error::Invalid);
        }
        let maximum = match request.framing {
            Framing::Length(n) if n <= maximum => n,
            Framing::Length(_) => return Err(Error::Capacity),
            Framing::Chunked => maximum,
        };
        let wire_maximum = maximum
            .checked_mul(8)
            .and_then(|n| n.checked_add(65536))
            .ok_or(Error::Capacity)?;
        let reader = BodyReader::new(request.framing, maximum, wire_maximum).map_err(body_error)?;
        let body_deadline = request.body_deadline.min(request.deadline);
        if control.stop_requested() || body_deadline.expired(clock.sample()?.monotonic) {
            return Err(Error::Deadline);
        }
        let output = maximum
            .checked_mul(2)
            .and_then(|n| n.checked_add(4096))
            .ok_or(Error::Capacity)?;
        let meter = Meter::new(
            request.deadline,
            Charge {
                io_bytes: work.foreground_io_bytes,
                records: work.foreground_records,
                output_bytes: output,
                ..Charge::default()
            },
        );

        Ok((
            Self {
                reader,
                maximum,
                body_deadline,
            },
            meter,
        ))
    }
    fn prepay_output(&self, clock: &dyn Clock, meter: &mut Meter) -> Result<(), Error> {
        charge(
            clock,
            meter,
            0,
            self.maximum.checked_add(4096).ok_or(Error::Capacity)?,
        )
    }
    pub(crate) fn read(
        self,
        request: &Request<'_>,
        sender: &mut Sender<'_>,
        meter: &mut Meter,
        budget: &td_alloc::Budget,
    ) -> Result<td_alloc::Buffer<u8>, Error> {
        self.prepay_output(sender.clock, meter)?;
        let mut bytes = td_alloc::BudgetVec::with_capacity(
            budget,
            usize::try_from(self.maximum).map_err(|_| Error::Capacity)?,
        )
        .map_err(|_| Error::Busy)?;
        let Self {
            mut reader,
            maximum,
            body_deadline,
        } = self;
        let mut count = 0usize;
        sender.check()?;
        if request.expect_continue {
            sender.idle =
                timers::deadline(sender.last, sender.timeouts.limits().response_idle_seconds)
                    .map_err(|_| Error::Invalid)?
                    .min(body_deadline);
            sender.write(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            sender.flush()?;
        }
        sender.check()?;
        sender.idle = timers::deadline(sender.last, sender.timeouts.limits().body_idle_seconds)
            .map_err(|_| Error::Invalid)?
            .min(body_deadline);
        let mut input = [0; QUANTUM];
        let mut output = [0; QUANTUM];
        let mut used = request.prefix.len();
        charge(sender.clock, meter, used as u64, 0)?;
        input
            .get_mut(..used)
            .ok_or(Error::Invalid)?
            .copy_from_slice(request.prefix);
        loop {
            sender.check()?;
            charge(sender.clock, meter, 0, 0)?;
            let progress = reader
                .feed(input.get(..used).ok_or(Error::Invalid)?, &mut output)
                .map_err(body_error)?;
            if progress.written != 0 {
                charge(sender.clock, meter, progress.written as u64, 0)?;
                count = count.checked_add(progress.written).ok_or(Error::Capacity)?;
                if count as u64 > maximum {
                    return Err(Error::Capacity);
                }
                bytes
                    .try_extend_from_slice(output.get(..progress.written).ok_or(Error::Invalid)?)
                    .map_err(|_| Error::Busy)?;
                output
                    .get_mut(..progress.written)
                    .ok_or(Error::Invalid)?
                    .fill(0);
            }
            if progress.consumed != used {
                return Err(Error::Invalid);
            }
            if progress.complete {
                break;
            }
            input.fill(0);
            used = match sender.transport.read(&mut input)? {
                IoProgress::Bytes(n) if n > 0 && n <= input.len() => {
                    sender.check()?;
                    charge(sender.clock, meter, n as u64, 0)?;
                    sender.idle =
                        timers::deadline(sender.last, sender.timeouts.limits().body_idle_seconds)
                            .map_err(|_| Error::Invalid)?
                            .min(body_deadline);
                    n
                }
                IoProgress::Pending => {
                    std::thread::sleep(Duration::from_millis(5));
                    0
                }
                _ => return Err(Error::Invalid),
            };
        }
        sender.check()?;

        Ok(bytes.freeze())
    }
}

fn charge(
    clock: &dyn Clock,
    meter: &mut Meter,
    io_bytes: u64,
    output_bytes: u64,
) -> Result<(), Error> {
    meter
        .charge(
            clock.sample()?.monotonic,
            Charge {
                io_bytes,
                output_bytes,
                records: 1,
                ..Charge::default()
            },
        )
        .map_err(|error| {
            if error == Stop::Deadline {
                Error::Deadline
            } else {
                Error::Capacity
            }
        })
}
fn body_error(error: crate::http_request::Error) -> Error {
    match error {
        crate::http_request::Error::Limit => Error::Capacity,
        _ => Error::Invalid,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::{
        admission::{timers::NetworkLimits, DiskLimits, ViewMode},
        ids::{AccountId, DeviceId},
        ports::{FlushProgress, Tick, Time, Transport},
    };
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Now(AtomicU64);
    impl Clock for Now {
        fn sample(&self) -> Result<Time, Error> {
            Ok(Time {
                utc_ms: 0,
                monotonic: Tick(self.0.load(Ordering::Relaxed)),
            })
        }
    }
    /// Gives `step` bytes a read, moving the clock by `delay` each time.
    struct Wire<'a> {
        input: &'a [u8],
        step: usize,
        delay: u64,
        clock: &'a Now,
        written: Vec<u8>,
    }
    impl Transport for Wire<'_> {
        fn read(&mut self, output: &mut [u8]) -> Result<IoProgress, Error> {
            self.clock.0.fetch_add(self.delay, Ordering::Relaxed);
            let count = self.step.min(output.len()).min(self.input.len());
            let (now, later) = self.input.split_at(count);
            output.get_mut(..count).unwrap().copy_from_slice(now);
            self.input = later;
            Ok(IoProgress::Bytes(count))
        }
        fn write(&mut self, bytes: &[u8]) -> Result<IoProgress, Error> {
            self.written.extend_from_slice(bytes);
            Ok(IoProgress::Bytes(bytes.len()))
        }
        fn flush(&mut self) -> Result<FlushProgress, Error> {
            Ok(FlushProgress::Complete)
        }
        fn close(&mut self) -> Result<FlushProgress, Error> {
            Ok(FlushProgress::Complete)
        }
        fn abort(&mut self) {}
    }

    struct Case<'a> {
        framing: Framing,
        content_type: &'a str,
        prefix: &'a [u8],
        rest: &'a [u8],
        step: usize,
        delay: u64,
        expect_continue: bool,
        maximum: u64,
    }
    impl Default for Case<'_> {
        fn default() -> Self {
            Self {
                framing: Framing::Length(8),
                content_type: "text/plain",
                prefix: b"abc",
                rest: b"defgh",
                step: 2,
                delay: 0,
                expect_continue: false,
                maximum: 64,
            }
        }
    }
    impl Case<'_> {
        fn run(&self) -> (Result<Vec<u8>, Error>, Vec<u8>) {
            let resources = crate::limits::Limits::default().plan().unwrap();
            let work = WorkLimits::default();
            let admission = DiskLimits::default()
                .plan(&resources, work, ViewMode::OnlineBackground)
                .unwrap();
            let timeouts = NetworkLimits::default().plan(&admission).unwrap();
            let credentials = crate::http_auth::parse_basic(Some("Basic dTpw")).unwrap();
            let deadline = Deadline::after(Tick(1), 10_000_000).unwrap();
            let request = Request {
                account: AccountId::from_bytes([1; 16]),
                device: DeviceId::from_bytes([2; 16]),
                credentials: &credentials,
                framing: self.framing,
                content_type: self.content_type,
                prefix: self.prefix,
                deadline,
                body_deadline: deadline,
                expect_continue: self.expect_continue,
            };
            let clock = Now(AtomicU64::new(1));
            let control = Control::default();
            let mut wire = Wire {
                input: self.rest,
                step: self.step,
                delay: self.delay,
                clock: &clock,
                written: Vec::new(),
            };
            let budget = td_alloc::Budget::new(4096).unwrap();
            let result = Plan::start(&request, &clock, &control, admission.work(), self.maximum)
                .and_then(|(plan, mut meter)| {
                    let until = plan.body_deadline;
                    let mut sender = Sender::new(&mut wire, &control, &clock, &timeouts, until)?;
                    plan.read(&request, &mut sender, &mut meter, &budget)
                        .map(|bytes| bytes.to_vec())
                });
            assert_eq!(budget.used(), td_alloc::Budget::metadata_bytes());
            (result, wire.written)
        }
    }

    #[test]
    fn a_body_in_pieces_arrives_whole_and_is_invited_only_when_asked() {
        let (body, written) = Case::default().run();
        assert_eq!(body.unwrap(), b"abcdefgh");
        assert!(written.is_empty());
        let (body, written) = Case {
            framing: Framing::Chunked,
            prefix: b"",
            rest: b"3\r\nabc\r\n5\r\ndefgh\r\n0\r\n\r\n",
            step: 1,
            expect_continue: true,
            ..Case::default()
        }
        .run();
        assert_eq!(body.unwrap(), b"abcdefgh");
        assert_eq!(written, b"HTTP/1.1 100 Continue\r\n\r\n");
    }

    #[test]
    fn a_body_past_its_limits_is_refused() {
        let long = "x".repeat(1025);
        for (case, error) in [
            (
                Case {
                    framing: Framing::Length(65),
                    expect_continue: true,
                    ..Case::default()
                },
                Error::Capacity,
            ),
            (
                Case {
                    framing: Framing::Chunked,
                    prefix: b"",
                    rest: b"5\r\nabcde\r\n",
                    maximum: 4,
                    ..Case::default()
                },
                Error::Capacity,
            ),
            (
                Case {
                    content_type: &long,
                    ..Case::default()
                },
                Error::Capacity,
            ),
            (
                Case {
                    content_type: "",
                    ..Case::default()
                },
                Error::Invalid,
            ),
            (
                Case {
                    content_type: "text/\u{e9}",
                    ..Case::default()
                },
                Error::Invalid,
            ),
            // The peer closes early.
            (
                Case {
                    rest: b"de",
                    ..Case::default()
                },
                Error::Invalid,
            ),
            // The peer stays silent for longer than an idle body may.
            (
                Case {
                    delay: 3_600_000,
                    ..Case::default()
                },
                Error::Deadline,
            ),
        ] {
            let (body, written) = case.run();
            assert_eq!(body, Err(error));
            assert!(written.is_empty());
        }
    }
}
