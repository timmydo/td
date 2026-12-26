//! Shared SMTP setup on the admitted relay worker.
#![allow(
    clippy::result_large_err,
    reason = "Inline passive custody avoids allocation on setup failure."
)]
use crate::{
    admission::work::{Charge, Meter, Stop},
    clock::RuntimeClock,
    config::{materialize::ResolvedProfile, outbound},
    dns_owner::Configured,
    generations::GenerationLease,
    ports::{self, Clock, Deadline, Entropy, Handshake, Resolver, TlsTransport},
    route_health::Failure,
    smtp_relay_auth as auth, smtp_relay_ehlo as ehlo,
    tls_admission::HandshakePool,
    tls_io::{TlsWireStorage, TLS_WIRE_BYTES},
    tls_policy::{
        ClientUpgradeProgress, RelayStartTls, RelayStartTlsProgress, SessionRefusal,
        SessionReservation, TlsConnection, TlsPolicies, TlsRefused, UpgradeScratch,
    },
    transport::TcpTransport,
};
use std::{net::IpAddr, num::NonZeroU64, sync::Arc, time::Duration};

pub(crate) trait Plan {
    type Refusal;
    fn clock(&self) -> Arc<RuntimeClock>;
    fn accepts(&self, policy: ports::TlsPolicyId) -> bool;
    fn deadline(&self, meter: &Meter) -> Result<Deadline, ports::Error>;
    /// When the connection ends, no matter who still uses it.
    fn session(&self, meter: &Meter) -> Result<Deadline, ports::Error> {
        self.deadline(meter)
    }
    fn validate(&mut self, database: &mut Meter) -> Result<(), Self::Refusal>;
}
pub(crate) trait Profile {
    fn configuration(&self) -> &ResolvedProfile;
    fn policies(&self) -> &GenerationLease<TlsPolicies>;
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stage {
    Admission,
    Resolve,
    Dial,
    StartTls,
    Handshake,
    Ehlo,
    Auth,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error<F> {
    Protocol(ports::Error),
    Publication(F),
}
/// Cells are reserved by the owning worker and reused between setup phases.
pub struct Scratch<'a> {
    pub input: &'a mut [u8],
    pub first: &'a mut [u8],
    pub second: &'a mut [u8],
    pub third: &'a mut [u8],
    pub command: &'a mut [u8],
    pub plain: &'a mut [u8],
    pub encoded: &'a mut [u8],
    pub dns: &'a mut [u8],
    pub dns_cache: &'a mut crate::dns_owner::Cache,
}
impl Scratch<'_> {
    fn ehlo(&mut self) -> ehlo::Scratch<'_> {
        ehlo::Scratch {
            input: self.input,
            greeting: self.first,
            reply: self.second,
            command: self.command,
        }
    }
    fn auth(&mut self) -> auth::Scratch<'_> {
        auth::Scratch {
            input: self.input,
            first_reply: self.first,
            second_reply: self.second,
            third_reply: self.third,
            plain: self.plain,
            encoded: self.encoded,
        }
    }
}
pub(crate) struct SocketFailure<B: TlsWireStorage, F> {
    pub(crate) stage: Stage,
    pub(crate) error: Error<F>,
    /// The smart host does not take this user name and password.
    pub(crate) auth_rejected: bool,
    /// The peer and the reason, if TLS did not come about with it.
    pub(crate) refused: Option<TlsRefused>,
    pub(crate) buffers: Result<(B, B), ports::Error>,
}
impl<B: TlsWireStorage, F> SocketFailure<B, F> {
    fn local(stage: Stage, error: ports::Error, buffers: Result<(B, B), ports::Error>) -> Self {
        Self {
            stage,
            error: Error::Protocol(error),
            auth_rejected: false,
            refused: None,
            buffers,
        }
    }
    fn session(stage: Stage, value: SessionRefusal<B>) -> Self {
        Self::local(stage, value.error(), Ok(value.into_buffers()))
    }
    /// What this failure says about the route. Rejected credentials and a
    /// failed TLS identity hold it for an operator; a smart host that could
    /// not be reached backs it off. A local refusal says nothing about it.
    /// `remote_idle`: the step ran out while the attempt had time left.
    pub(crate) fn route(&self, remote_idle: bool) -> Option<Failure> {
        match self.error {
            _ if self.auth_rejected => Some(Failure::Auth),
            Error::Protocol(ports::Error::Tls) => Some(Failure::Tls),
            Error::Protocol(ports::Error::Dns | ports::Error::Io { .. }) => Some(Failure::Network),
            _ if remote_idle => Some(Failure::Network),
            _ => None,
        }
    }
}
fn charge(
    clock: &dyn Clock,
    cap: Deadline,
    meter: &mut Meter,
    io_bytes: u64,
) -> Result<(), ports::Error> {
    let now = clock.sample()?.monotonic;
    if cap.expired(now) {
        return Err(ports::Error::Deadline);
    }
    meter
        .charge(
            now,
            Charge {
                records: 1,
                io_bytes,
                ..Charge::default()
            },
        )
        .map_err(|stop| match stop {
            Stop::Deadline => ports::Error::Deadline,
            _ => ports::Error::Capacity,
        })
}
fn pause(clock: &dyn Clock, cap: Deadline) -> Result<(), ports::Error> {
    let now = clock.sample()?.monotonic;
    if cap.expired(now) {
        return Err(ports::Error::Deadline);
    }
    let remaining = Duration::from_millis(cap.tick().0.saturating_sub(now.0));
    std::thread::sleep(remaining.min(Duration::from_millis(5)));
    if cap.expired(clock.sample()?.monotonic) {
        return Err(ports::Error::Deadline);
    }
    Ok(())
}
#[allow(
    clippy::too_many_arguments,
    reason = "All setup custody remains on one owning worker."
)]
pub(crate) fn setup<B: TlsWireStorage, E: Entropy, P: Plan>(
    plan: &mut P,
    profile: &impl Profile,
    pool: &HandshakePool,
    input: B,
    output: B,
    scratch: &mut Scratch<'_>,
    entropy: E,
    wire: &mut Meter,
    database: &mut Meter,
) -> Result<auth::Session<B>, SocketFailure<B, P::Refusal>> {
    let clock = plan.clock();
    let candidate = profile.configuration().candidate();
    let mut hostname_bytes = [0; 255];
    let before_socket = (|| {
        let policy = TlsPolicies::relay(profile.policies())?;
        if !plan.accepts(policy) {
            return Err(ports::Error::Forbidden);
        }
        let (host, port, transport) =
            TlsPolicies::destination(profile.policies(), policy)?.ok_or(ports::Error::Invalid)?;
        let outbound = candidate.outbound().map_err(|_| ports::Error::Invalid)?;
        let relay = outbound.relay().map_err(|_| ports::Error::Invalid)?;
        let password = profile
            .configuration()
            .relay_password()
            .map_err(|_| ports::Error::Invalid)?;
        let cap = plan.deadline(wire)?;
        // Admission above is the fresh pre-resolution authority observation.
        charge(clock.as_ref(), cap, wire, 0)?;
        let mut addresses = [IpAddr::from([0, 0, 0, 0]); crate::dns_reply::MAX_ADDRESSES];
        let (hostname, resolution) = candidate
            .with_graph(|records, text| {
                let graph = records.view(text).map_err(|_| ports::Error::Invalid)?;
                let hostname = graph
                    .domains()
                    .map_err(|_| ports::Error::Invalid)?
                    .hostname()
                    .map_err(|_| ports::Error::Invalid)?;
                let certificates = graph.certificates().map_err(|_| ports::Error::Invalid)?;
                let mut resolver = Configured::new(
                    outbound,
                    certificates,
                    NonZeroU64::new(profile.policies().id().get()).ok_or(ports::Error::Invalid)?,
                    &clock,
                    entropy,
                    scratch.dns,
                    scratch.dns_cache,
                )?;
                let result = resolver.resolve(host, cap, &mut addresses)?;
                hostname_bytes
                    .get_mut(..hostname.len())
                    .ok_or(ports::Error::Capacity)?
                    .copy_from_slice(hostname.as_bytes());
                Ok::<_, ports::Error>((hostname.len(), result))
            })
            .map_err(|_| ports::Error::Invalid)??;
        let hostname = std::str::from_utf8(
            hostname_bytes
                .get(..hostname)
                .ok_or(ports::Error::Invalid)?,
        )
        .map_err(|_| ports::Error::Invalid)?;
        Ok((
            policy,
            port,
            transport,
            hostname,
            relay.username,
            password,
            addresses,
            resolution.count,
        ))
    })();
    let (policy, port, transport, hostname, username, password, addresses, count) =
        match before_socket {
            Ok(value) => value,
            Err(error) => {
                return Err(SocketFailure::local(
                    Stage::Resolve,
                    error,
                    Ok((input, output)),
                ))
            }
        };
    if let Err(error) = plan.validate(database) {
        return Err(SocketFailure {
            stage: Stage::Dial,
            error: Error::Publication(error),
            auth_rejected: false,
            refused: None,
            buffers: Ok((input, output)),
        });
    }
    let cap = match plan.deadline(wire) {
        Ok(cap) => cap,
        Err(error) => {
            return Err(SocketFailure::local(
                Stage::Dial,
                error,
                Ok((input, output)),
            ))
        }
    };
    let plain = match addresses
        .get(..count)
        .ok_or(ports::Error::Invalid)
        .and_then(|addresses| crate::outbound_dial::connect(addresses, port, &clock, cap, wire))
    {
        Ok(plain) => plain,
        Err(error) => {
            return Err(SocketFailure::local(
                Stage::Dial,
                error,
                Ok((input, output)),
            ))
        }
    };
    let reserved = TlsPolicies::reserve_session(
        GenerationLease::<TlsPolicies>::clone(profile.policies()),
        policy,
        pool,
        input,
        output,
    )
    .and_then(|prepared| prepared.construct())
    .map_err(|error| SocketFailure::session(Stage::Handshake, error))?;
    open(
        plan,
        clock,
        reserved,
        plain,
        Peer {
            transport,
            hostname,
            username,
            password,
        },
        scratch,
        wire,
        database,
    )
}
/// What the selected configuration says about the connected smart host.
pub(crate) struct Peer<'a> {
    pub(crate) transport: outbound::Transport,
    pub(crate) hostname: &'a str,
    pub(crate) username: &'a str,
    pub(crate) password: &'a str,
}
/// Greeting, TLS, EHLO and AUTH on one connected socket.
#[allow(
    clippy::too_many_arguments,
    reason = "All setup custody remains on one owning worker."
)]
pub(crate) fn open<B: TlsWireStorage, P: Plan>(
    plan: &mut P,
    clock: Arc<dyn Clock>,
    reserved: SessionReservation<B>,
    plain: TcpTransport,
    peer: Peer<'_>,
    scratch: &mut Scratch<'_>,
    wire: &mut Meter,
    database: &mut Meter,
) -> Result<auth::Session<B>, SocketFailure<B, P::Refusal>> {
    let Peer {
        transport,
        hostname,
        username,
        password,
    } = peer;
    let deadlines = plan
        .deadline(wire)
        .and_then(|cap| Ok((cap, plan.session(wire)?)));
    let (cap, end) = match deadlines {
        Ok(deadlines) => deadlines,
        Err(error) => {
            return Err(SocketFailure::local(
                match transport {
                    outbound::Transport::ImplicitTls => Stage::Handshake,
                    outbound::Transport::RequiredStartTls => Stage::StartTls,
                },
                error,
                Ok(reserved.into_buffers()),
            ))
        }
    };
    let mut connection: TlsConnection<B> =
        match transport {
            outbound::Transport::ImplicitTls => reserved
                .handoff(plain, &[], clock.clone(), end, cap)
                .map_err(|error| SocketFailure::session(Stage::Handshake, error))?,
            outbound::Transport::RequiredStartTls => {
                let mut initial = RelayStartTls::new(
                    reserved,
                    plain,
                    hostname,
                    scratch.ehlo(),
                    clock.clone(),
                    end,
                    cap,
                )
                .map_err(|error| SocketFailure::session(Stage::StartTls, error))?;
                let ready = loop {
                    if let Err(error) = charge(clock.as_ref(), cap, wire, 512) {
                        return Err(SocketFailure::local(
                            Stage::StartTls,
                            error,
                            Ok(initial.into_buffers()),
                        ));
                    }
                    match initial
                        .advance()
                        .map_err(|error| SocketFailure::session(Stage::StartTls, error))?
                    {
                        RelayStartTlsProgress::Ready(ready) => break ready,
                        RelayStartTlsProgress::Pending(next) => initial = next,
                    }
                    if let Err(error) = pause(clock.as_ref(), cap) {
                        return Err(SocketFailure::local(
                            Stage::StartTls,
                            error,
                            Ok(initial.into_buffers()),
                        ));
                    }
                };
                let mut upgrade = ready
                    .upgrade(UpgradeScratch {
                        input: scratch.input,
                        reply: scratch.first,
                    })
                    .map_err(|error| SocketFailure::session(Stage::StartTls, error))?;
                loop {
                    if let Err(error) = charge(clock.as_ref(), cap, wire, 512) {
                        return Err(SocketFailure::local(
                            Stage::StartTls,
                            error,
                            Ok(upgrade.into_buffers()),
                        ));
                    }
                    match upgrade
                        .advance()
                        .map_err(|error| SocketFailure::session(Stage::StartTls, error))?
                    {
                        ClientUpgradeProgress::Tls(connection) => break connection,
                        ClientUpgradeProgress::Pending(next) => upgrade = next,
                    }
                    if let Err(error) = pause(clock.as_ref(), cap) {
                        return Err(SocketFailure::local(
                            Stage::StartTls,
                            error,
                            Ok(upgrade.into_buffers()),
                        ));
                    }
                }
            }
        };
    loop {
        let turn = charge(clock.as_ref(), cap, wire, 2 * TLS_WIRE_BYTES as u64)
            .and_then(|()| connection.handshake(cap));
        match turn {
            Ok(Handshake::Complete(_)) => break,
            Ok(Handshake::Pending) => {}
            Err(error) => {
                let refused = connection.refusal();
                let buffers = connection.into_buffers();
                return Err(SocketFailure {
                    refused,
                    ..SocketFailure::local(Stage::Handshake, error, buffers)
                });
            }
        }
        if let Err(error) = pause(clock.as_ref(), cap) {
            return Err(SocketFailure::local(
                Stage::Handshake,
                error,
                connection.into_buffers(),
            ));
        }
    }
    let mut exchange =
        ehlo::Exchange::new(connection, hostname, scratch.ehlo(), clock.clone(), cap).map_err(
            |failure| SocketFailure::local(Stage::Ehlo, failure.error, failure.into_buffers()),
        )?;
    let session = loop {
        if let Err(error) = charge(clock.as_ref(), cap, wire, 2 * TLS_WIRE_BYTES as u64) {
            return Err(SocketFailure::local(
                Stage::Ehlo,
                error,
                exchange.into_buffers(),
            ));
        }
        match exchange.advance().map_err(|failure| {
            SocketFailure::local(Stage::Ehlo, failure.error, failure.into_buffers())
        })? {
            ehlo::Progress::Ready(session) => break session,
            ehlo::Progress::Pending(next) => exchange = next,
        }
        if let Err(error) = pause(clock.as_ref(), cap) {
            return Err(SocketFailure::local(
                Stage::Ehlo,
                error,
                exchange.into_buffers(),
            ));
        }
    };
    if let Err(error) = plan.validate(database) {
        return Err(SocketFailure {
            stage: Stage::Auth,
            error: Error::Publication(error),
            auth_rejected: false,
            refused: None,
            buffers: session.into_buffers(),
        });
    }
    let cap = match plan.deadline(wire) {
        Ok(cap) => cap,
        Err(error) => {
            return Err(SocketFailure::local(
                Stage::Auth,
                error,
                session.into_buffers(),
            ))
        }
    };
    let mut exchange = auth::Exchange::new(
        session,
        username,
        password,
        scratch.auth(),
        clock.clone(),
        cap,
        wire,
    )
    .and_then(auth::Exchange::with_initial_response)
    .map_err(|failure| SocketFailure::local(Stage::Auth, failure.error, failure.into_buffers()))?;
    loop {
        match exchange.advance() {
            Ok(auth::Progress::Ready(session)) => return Ok(session),
            Ok(auth::Progress::Pending(next)) => exchange = next,
            Err(failure) => {
                return Err(SocketFailure {
                    stage: Stage::Auth,
                    error: Error::Protocol(failure.error),
                    auth_rejected: matches!(failure.peer_rejection(), Some(530 | 534 | 535 | 538)),
                    refused: None,
                    buffers: failure.into_buffers(),
                })
            }
        }
        if let Err(error) = pause(clock.as_ref(), cap) {
            return Err(SocketFailure::local(
                Stage::Auth,
                error,
                exchange.into_buffers(),
            ));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn setup_turns_share_finite_precharged_work() {
        let clock = RuntimeClock::new();
        let cap = Deadline::after(clock.sample().unwrap().monotonic, 1000).unwrap();
        let cost = 2 * TLS_WIRE_BYTES as u64;
        for allowance in [
            Charge {
                records: 0,
                io_bytes: cost,
                ..Charge::default()
            },
            Charge {
                records: 1,
                io_bytes: cost - 1,
                ..Charge::default()
            },
        ] {
            assert_eq!(
                charge(&clock, cap, &mut Meter::new(cap, allowance), cost),
                Err(ports::Error::Capacity)
            );
        }
        let mut meter = Meter::new(
            cap,
            Charge {
                records: 3,
                io_bytes: 512 + 2 * cost,
                ..Charge::default()
            },
        );
        charge(&clock, cap, &mut meter, 512).unwrap();
        charge(&clock, cap, &mut meter, cost).unwrap();
        charge(&clock, cap, &mut meter, cost).unwrap();
        assert_eq!(
            charge(&clock, cap, &mut meter, cost),
            Err(ports::Error::Capacity)
        );
        let expired = Deadline::after(ports::Tick(0), 0).unwrap();
        assert_eq!(
            charge(
                &clock,
                expired,
                &mut Meter::new(
                    cap,
                    Charge {
                        records: 1,
                        ..Charge::default()
                    }
                ),
                0
            ),
            Err(ports::Error::Deadline)
        );
    }
}
