//! Freeze one verified Email and implicit envelope before queue publication.
use crate::{
    admission::work::{Charge, Meter},
    clock::RuntimeClock,
    device_credentials::Presented,
    ids::{DeviceId, EmailId, IdentityId},
    ports::{self, Clock, Deadline},
    postgres_body::Metadata,
    postgres_probe::{self, Request},
    postgres_read,
    postgres_runtime_profile::Binding,
    submission_envelope,
    submission_freeze::{self, charge, Output},
};
use std::{sync::Arc, time::Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Read(postgres_read::Error),
    Work(ports::Error),
    Envelope(submission_envelope::Error),
    Headers,
    Identity,
    Unauthenticated,
    State,
    Capacity,
}

pub struct Input<'a> {
    pub binding: &'a Binding,
    pub email: EmailId,
    pub identity: IdentityId,
    pub expected: Option<u64>,
}

struct Data {
    binding: Binding,
    device: DeviceId,
    identity: IdentityId,
    expected: Option<u64>,
    source: Metadata,
    output: Output,
}
impl From<submission_freeze::Error> for Error {
    fn from(error: submission_freeze::Error) -> Self {
        match error {
            submission_freeze::Error::Work(e) => Self::Work(e),
            submission_freeze::Error::Envelope(e) => Self::Envelope(e),
            submission_freeze::Error::Headers => Self::Headers,
            submission_freeze::Error::Capacity => Self::Capacity,
        }
    }
}
/// Passive preparation only. Publication must recheck configuration, device,
/// source identity, state and quotas in its account transaction.
#[derive(Clone)]
pub struct Prepared(Arc<Data>);
impl Prepared {
    pub fn binding(&self) -> &Binding {
        &self.0.binding
    }
    pub fn device(&self) -> DeviceId {
        self.0.device
    }
    pub fn identity(&self) -> IdentityId {
        self.0.identity
    }
    pub fn expected(&self) -> Option<u64> {
        self.0.expected
    }
    pub fn source(&self) -> Metadata {
        self.0.source
    }
    pub fn bytes(&self) -> &[u8] {
        &self.0.output.bytes
    }
    pub fn reverse_path(&self) -> &str {
        &self.0.output.reverse_path
    }
    pub fn recipients(&self) -> impl ExactSizeIterator<Item = &str> {
        self.0
            .output
            .recipients
            .iter()
            .map(td_alloc::BudgetString::as_str)
    }
}
impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PreparedSubmission(<redacted>)")
    }
}

/// Read and verify under one authenticated snapshot, then release it. No
/// password, connection, quota reservation or delivery responsibility escapes.
pub fn prepare(
    request: &Request<'_>,
    deadline: Instant,
    input: Input<'_>,
    password: &[u8],
) -> Result<Prepared, Error> {
    let left = deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero() && *left <= postgres_probe::MAX_DURATION)
        .ok_or(Error::Work(ports::Error::Deadline))?;
    let clock = RuntimeClock::new();
    let now = clock.sample().map_err(Error::Work)?.monotonic;
    let cap = Deadline::after(
        now,
        u64::try_from(left.as_millis()).map_err(|_| Error::Capacity)?,
    )
    .map_err(Error::Work)?;
    let maximum = input.binding.upload_maximum().min(32 * 1024 * 1024);
    let work = input.binding.work();
    let mut meter = Meter::new(
        cap,
        Charge {
            io_bytes: work.foreground_io_bytes,
            records: work.foreground_records,
            output_bytes: maximum as u64,
            ..Charge::default()
        },
    );
    prepare_with_meter(request, deadline, input, password, &mut meter, &clock)
}

struct PreparationClock<'a> {
    clock: &'a RuntimeClock,
    deadline: Instant,
}
impl Clock for PreparationClock<'_> {
    fn sample(&self) -> Result<ports::Time, ports::Error> {
        if Instant::now() >= self.deadline {
            return Err(ports::Error::Deadline);
        }
        self.clock.sample()
    }
}

/// Freeze using the original request work allowance. The caller still admits
/// database capacity and retained body memory before entering this helper.
pub fn prepare_with_meter(
    request: &Request<'_>,
    deadline: Instant,
    input: Input<'_>,
    password: &[u8],
    meter: &mut Meter,
    clock: &RuntimeClock,
) -> Result<Prepared, Error> {
    let device = Presented::parse(password)
        .ok_or(Error::Unauthenticated)?
        .id();
    let identity = input
        .binding
        .identity_email(input.identity)
        .ok_or(Error::Identity)?;
    let original =
        Deadline::after(ports::Tick(0), meter.deadline().tick().0).map_err(Error::Work)?;
    let deadline = deadline.min(clock.deadline_instant(original).map_err(Error::Work)?);
    if deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero() && *left <= postgres_probe::MAX_DURATION)
        .is_none()
    {
        return Err(Error::Work(ports::Error::Deadline));
    }
    let clock = PreparationClock { clock, deadline };
    charge(
        &clock,
        meter,
        Charge {
            records: 1,
            ..Charge::default()
        },
    )?;
    let maximum = input.binding.upload_maximum().min(32 * 1024 * 1024);
    let result = postgres_read::with_snapshot(request, deadline, input.binding, password, |view| {
        if input
            .expected
            .is_some_and(|expected| expected != view.identity().committed_sequence.number())
        {
            return Ok(Err(Error::State));
        }
        let metadata = view.email(input.email)?.ok_or(postgres_read::Error::Body(
            crate::postgres_body::Error::Missing,
        ))?;
        if metadata.body.length > maximum as u64 {
            return Ok(Err(Error::Capacity));
        }
        // Fund the reader's whole-body integrity pass before it starts.
        if let Err(error) = charge(
            &clock,
            meter,
            Charge {
                io_bytes: metadata.body.length,
                records: metadata.body.length.div_ceil(65536),
                ..Charge::default()
            },
        ) {
            return Ok(Err(error.into()));
        }
        view.with_body(input.email, |source, reader| {
            let Ok(memory) = td_alloc::Budget::new(36 * crate::limits::MIB) else {
                return Ok(Err(Error::Capacity));
            };
            Ok(submission_freeze::freeze(
                &memory,
                reader,
                identity,
                submission_freeze::Limits {
                    header_maximum: input.binding.header_maximum(),
                    recipient_maximum: input.binding.recipient_maximum(),
                    maximum,
                },
                &clock,
                meter,
            )
            .map_err(Error::from)
            .map(|output| {
                Prepared(Arc::new(Data {
                    binding: input.binding.clone(),
                    device,
                    identity: input.identity,
                    expected: input.expected,
                    source,
                    output,
                }))
            }))
        })
    })
    .map_err(Error::Read)??;
    if Instant::now() >= deadline {
        return Err(Error::Work(ports::Error::Deadline));
    }
    Ok(result)
}
