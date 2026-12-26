//! Inert configured relay setup retaining one native Prepared attempt.
#![allow(
    clippy::result_large_err,
    reason = "Inline passive custody avoids allocation on setup failure."
)]
pub use crate::smtp_relay_connect::{Scratch, Stage};
use crate::{
    admission::work::Meter,
    clock::RuntimeClock,
    config::materialize::ResolvedProfile,
    generations::GenerationLease,
    ports::{self, Clock, Deadline, Entropy},
    postgres_attempt_recovery as recovery,
    postgres_attempts::Dispatch,
    postgres_dispatch::{self as dispatch, FailedPrepared, MailPlan, PreparedResult},
    postgres_relay_mail as mail,
    postgres_runtime_profile::PublishedProfile,
    smtp_data_encode::Body,
    smtp_relay_auth as auth, smtp_relay_command as command,
    smtp_relay_connect::{self as connector, setup},
    tls_admission::HandshakePool,
    tls_io::{TlsWireStorage, TLS_WIRE_BYTES},
    tls_policy::{TlsPolicies, TlsRefused},
};
pub type Error = connector::Error<dispatch::Error>;

impl connector::Plan for MailPlan<'_, '_, '_> {
    type Refusal = dispatch::Error;
    fn clock(&self) -> std::sync::Arc<RuntimeClock> {
        self.runtime_clock()
    }
    fn accepts(&self, policy: ports::TlsPolicyId) -> bool {
        self.accepts_policy(policy)
    }
    fn deadline(&self, meter: &Meter) -> Result<Deadline, ports::Error> {
        deadline(self, meter)
    }
    fn validate(&mut self, database: &mut Meter) -> Result<(), dispatch::Error> {
        self.check_current(database).map(|_| ())
    }
}
impl connector::Profile for PublishedProfile {
    fn configuration(&self) -> &ResolvedProfile {
        &self.configuration
    }
    fn policies(&self) -> &GenerationLease<TlsPolicies> {
        &self.policies
    }
}
/// No live SMTP authority. Retain this identity if recovery preparation fails.
#[must_use = "prepare and settle interrupted recovery"]
pub struct ClosedInterruption {
    dispatch: Dispatch,
}
impl ClosedInterruption {
    pub fn prepare(self) -> Result<recovery::Recovery, RecoveryRefusal> {
        self.dispatch
            .interrupted(&[])
            .map_err(|error| RecoveryRefusal {
                error,
                retained: self,
            })
    }
}
pub struct RecoveryRefusal {
    pub error: recovery::Error,
    pub retained: ClosedInterruption,
}
#[must_use = "settle the closed attempt"]
pub enum Closed<'w, 'a, 'r> {
    Interrupted(ClosedInterruption),
    /// Ordered route-health and attempt retirement (AUTH, TLS or network).
    Auth(FailedPrepared<'w, 'a, 'r>),
}
pub struct Refusal<'w, 'a, 'r, B: TlsWireStorage> {
    pub stage: Stage,
    pub error: Error,
    pub closed: Closed<'w, 'a, 'r>,
    /// The peer and the reason, if TLS did not come about with it.
    pub refused: Option<TlsRefused>,
    pub buffers: Result<(B, B), ports::Error>,
}
/// Only bound MAIL or explicit closure can consume this authenticated owner.
#[must_use = "enter bound MAIL or close the attempt"]
pub struct ConnectedPrepared<'w, 'a, 'r, B: TlsWireStorage> {
    plan: MailPlan<'w, 'a, 'r>,
    session: auth::Session<B>,
    passive: ClosedInterruption,
}
pub struct MailRefusal<'w, 'a, 'r, B: TlsWireStorage> {
    pub failure: mail::Refusal<'w, 'a, 'r, B>,
    pub closed: ClosedInterruption,
}
impl<'w, 'a, 'r, B: TlsWireStorage> ConnectedPrepared<'w, 'a, 'r, B> {
    pub(crate) fn driver_context(&self) -> (ClosedInterruption, std::time::Instant) {
        (
            ClosedInterruption {
                dispatch: self.passive.dispatch.clone(),
            },
            self.plan.work_limit(),
        )
    }

    pub fn begin_mail<'m>(
        self,
        mode: Body,
        scratch: command::Scratch<'m>,
        wire: &'m mut Meter,
        database: &'m mut Meter,
    ) -> Result<mail::Exchange<'m, 'w, 'a, 'r, B>, MailRefusal<'w, 'a, 'r, B>> {
        let Self {
            mut plan,
            session,
            passive,
        } = self;
        if let Err(error) = plan
            .restrict_deadline(wire.deadline())
            .and_then(|()| plan.check_current(database))
            .and_then(|_| plan.reserve_checks(database))
        {
            return Err(MailRefusal {
                failure: mail::Refusal {
                    error: mail::Error::Publication(error),
                    retained: None,
                    buffers: session.into_buffers(),
                },
                closed: passive,
            });
        }
        mail::begin(plan, session, mode, scratch, wire, database).map_err(|failure| MailRefusal {
            failure,
            closed: passive,
        })
    }
    pub fn close(self) -> (ClosedInterruption, Result<(B, B), ports::Error>) {
        (self.passive, self.session.into_buffers())
    }
}
/// Run on an already admitted outbound worker. This does not spawn a worker or
/// activate the PostgreSQL backend. DNS has its separately bounded owner meter.
#[allow(
    clippy::too_many_arguments,
    reason = "All worker reservations are explicit borrowed inputs."
)]
pub fn connect<'w, 'a, 'r, B: TlsWireStorage, E: Entropy>(
    mut prepared: PreparedResult<'w, 'a, 'r>,
    profile: &PublishedProfile,
    pool: &HandshakePool,
    input: B,
    output: B,
    mut scratch: Scratch<'_>,
    entropy: E,
    wire: &mut Meter,
    database: &mut Meter,
) -> Result<ConnectedPrepared<'w, 'a, 'r, B>, Refusal<'w, 'a, 'r, B>> {
    let passive = ClosedInterruption {
        dispatch: prepared.passive_dispatch(),
    };
    let plan = prepared
        .restrict_deadline(wire.deadline())
        .and_then(|()| prepared.admit_envelope(database))
        .and_then(|plan| plan.reserve_mail());
    let mut plan = match plan {
        Ok(plan) => plan,
        Err(error) => {
            return Err(Refusal {
                stage: Stage::Admission,
                error: Error::Publication(error),
                closed: Closed::Interrupted(passive),
                refused: None,
                buffers: Ok((input, output)),
            })
        }
    };
    match setup(
        &mut plan,
        profile,
        pool,
        input,
        output,
        &mut scratch,
        entropy,
        wire,
        database,
    ) {
        Ok(session) => Ok(ConnectedPrepared {
            plan,
            session,
            passive,
        }),
        Err(failure) => {
            let remote_idle = failure.stage == Stage::Resolve
                && failure.error == Error::Protocol(ports::Error::Deadline)
                && deadline(&plan, wire)
                    .ok()
                    .zip(plan.runtime_clock().sample().ok())
                    .is_some_and(|(cap, now)| !cap.expired(now.monotonic));
            let closed = match failure.route(remote_idle) {
                Some(reason) => Closed::Auth(plan.into_failed(reason)),
                None => Closed::Interrupted(passive),
            };
            Err(Refusal {
                stage: failure.stage,
                error: failure.error,
                closed,
                refused: failure.refused,
                buffers: failure.buffers,
            })
        }
    }
}
fn deadline(plan: &MailPlan<'_, '_, '_>, meter: &Meter) -> Result<Deadline, ports::Error> {
    let clock = plan.runtime_clock();
    let bounded = clock.deadline_before(plan.work_limit())?;
    Deadline::after(
        ports::Tick(0),
        bounded
            .tick()
            .0
            .min(plan.original_deadline().tick().0)
            .min(meter.deadline().tick().0),
    )
}
const _: () = assert!(
    std::mem::size_of::<ConnectedPrepared<'static, 'static, 'static, Box<[u8; TLS_WIRE_BYTES]>>>()
        <= 8192
);
const _: () = assert!(std::mem::size_of::<Closed<'static, 'static, 'static>>() <= 2048);
