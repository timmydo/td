//! The connection to the smart host of the selected configuration.
use super::{
    attempt::{Connected, Smarthost, Unreachable},
    wire::{unlimited, Hold},
};
use crate::{
    admission::work::Meter,
    clock::RuntimeClock,
    config::materialize::ResolvedProfile,
    dns_owner::Cache,
    dns_transport::PACKET_BYTES,
    generations::GenerationLease,
    ports::{Clock, Deadline, Error, TlsPolicyId},
    smtp_relay_auth::{PLAIN_BYTES, RESPONSE_BYTES},
    smtp_relay_connect::{self as connector, setup, Plan, Profile, Scratch, SocketFailure, Stage},
    smtp_wire::LINE_BYTES,
    tls_admission::HandshakePool,
    tls_io::{TlsWireStorage, TLS_WIRE_BYTES},
    tls_policy::{TlsPolicies, TlsRefused},
};
use std::sync::Arc;
use td_alloc::{Budget, Buffer};
use td_crypto::SystemEntropy;

/// How long one stage of connecting may take: finding the address, the way
/// from there to the smart host's greeting, and logging in. A lease outlasts
/// each.
const STAGE_MS: u64 = 15_000;
/// How long a connection may last. The largest message then needs a line of
/// two kilobytes a second.
const SESSION_MS: u64 = 5 * 3_600_000;

/// Where a connection failed, for the log.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Failed {
    pub stage: Stage,
    pub error: Error,
    /// The smart host's address and the reason, if TLS did not come about.
    pub refused: Option<TlsRefused>,
}

/// The smart host of a configuration, and what its connections work with.
pub struct Host<'a> {
    way: Way<'a>,
    handshakes: &'a HandshakePool,
    clock: Arc<RuntimeClock>,
    memory: Buffer<u8>,
    names: Cache,
    failed: Option<Failed>,
}

struct Way<'a> {
    configuration: &'a ResolvedProfile,
    policies: &'a GenerationLease<TlsPolicies>,
}
impl Profile for Way<'_> {
    fn configuration(&self) -> &ResolvedProfile {
        self.configuration
    }
    fn policies(&self) -> &GenerationLease<TlsPolicies> {
        self.policies
    }
}

impl<'a> Host<'a> {
    pub fn new(
        configuration: &'a ResolvedProfile,
        policies: &'a GenerationLease<TlsPolicies>,
        handshakes: &'a HandshakePool,
        clock: Arc<RuntimeClock>,
        budget: &Budget,
    ) -> Result<Self, Error> {
        Ok(Self {
            way: Way {
                configuration,
                policies,
            },
            handshakes,
            clock,
            memory: Buffer::filled(budget, MEMORY, 0u8).map_err(|_| Error::Capacity)?,
            names: Cache::default(),
            failed: None,
        })
    }
}

impl Smarthost for Host<'_> {
    type Wire<'w>
        = &'w mut [u8; TLS_WIRE_BYTES]
    where
        Self: 'w;

    fn failed(&mut self) -> Option<Failed> {
        self.failed.take()
    }

    fn connect<'w>(
        &'w mut self,
        hold: &mut Hold<'_>,
    ) -> Result<Connected<Self::Wire<'w>>, Unreachable> {
        let failed = &mut self.failed;
        let mut local = |error| {
            *failed = Some(Failed {
                stage: Stage::Admission,
                error,
                refused: None,
            });
            Unreachable(None)
        };
        let entropy = SystemEntropy::try_new().map_err(|error| local(error.into()))?;
        let mut stages = Stages::new(self.clock.clone(), hold).map_err(&mut local)?;
        let end = stages.end;
        let (input, output, mut scratch) =
            cells(&mut self.memory, &mut self.names).ok_or_else(|| local(Error::Capacity))?;
        let result = setup(
            &mut stages,
            &self.way,
            self.handshakes,
            input,
            output,
            &mut scratch,
            entropy,
            &mut Meter::new(end, unlimited()),
            &mut Meter::new(end, unlimited()),
        );
        match result {
            Ok(session) => Ok(Connected { session, end }),
            Err(failure) => {
                let (reached, why) = stages.failed(failure);
                self.failed = Some(why);
                Err(reached)
            }
        }
    }
}

/// The stages of connecting, each with its own time.
pub(in crate::tddb) struct Stages<'h, 'f> {
    clock: Arc<RuntimeClock>,
    hold: &'h mut Hold<'f>,
    /// When the present stage ends, and when the connection does.
    stage: Deadline,
    pub(in crate::tddb) end: Deadline,
}

impl<'h, 'f> Stages<'h, 'f> {
    pub(in crate::tddb) fn new(
        clock: Arc<RuntimeClock>,
        hold: &'h mut Hold<'f>,
    ) -> Result<Self, Error> {
        let now = clock.sample()?.monotonic;
        Ok(Self {
            stage: Deadline::after(now, STAGE_MS)?,
            end: Deadline::after(now, SESSION_MS)?,
            clock,
            hold,
        })
    }

    /// What a failure says about the smart host, and what to log.
    pub(in crate::tddb) fn failed<B: TlsWireStorage>(
        &self,
        failure: SocketFailure<B, Error>,
    ) -> (Unreachable, Failed) {
        let (connector::Error::Protocol(error) | connector::Error::Publication(error)) =
            failure.error;
        // A stage ends by itself only while the smart host is silent.
        let silent = failure.error == connector::Error::Protocol(Error::Deadline);
        let failed = Failed {
            stage: failure.stage,
            error,
            refused: failure.refused,
        };
        (Unreachable(failure.route(silent)), failed)
    }
}

impl Plan for Stages<'_, '_> {
    type Refusal = Error;
    fn clock(&self) -> Arc<RuntimeClock> {
        self.clock.clone()
    }
    /// The route and the smart host are of one configuration.
    fn accepts(&self, _: TlsPolicyId) -> bool {
        true
    }
    fn deadline(&self, _: &Meter) -> Result<Deadline, Error> {
        Ok(self.stage)
    }
    fn session(&self, _: &Meter) -> Result<Deadline, Error> {
        Ok(self.end)
    }
    /// The next stage begins.
    fn validate(&mut self, _: &mut Meter) -> Result<(), Error> {
        (self.hold)()?;
        self.stage = Deadline::after(self.clock.sample()?.monotonic, STAGE_MS)?;
        Ok(())
    }
}

/// The bytes a connection and its beginning work in.
const MEMORY: usize =
    2 * TLS_WIRE_BYTES + 5 * LINE_BYTES + PLAIN_BYTES + RESPONSE_BYTES + PACKET_BYTES;

type Wire<'w> = &'w mut [u8; TLS_WIRE_BYTES];

fn cells<'w>(
    memory: &'w mut [u8],
    names: &'w mut Cache,
) -> Option<(Wire<'w>, Wire<'w>, Scratch<'w>)> {
    let (input, rest) = memory.split_first_chunk_mut()?;
    let (output, mut rest) = rest.split_first_chunk_mut()?;
    let mut cell = |bytes| {
        let (cell, after) = std::mem::take(&mut rest).split_at_mut_checked(bytes)?;
        rest = after;
        Some(cell)
    };
    let scratch = Scratch {
        input: cell(LINE_BYTES)?,
        first: cell(LINE_BYTES)?,
        second: cell(LINE_BYTES)?,
        third: cell(LINE_BYTES)?,
        command: cell(LINE_BYTES)?,
        plain: cell(PLAIN_BYTES)?,
        encoded: cell(RESPONSE_BYTES)?,
        dns: cell(PACKET_BYTES)?,
        dns_cache: names,
    };
    Some((input, output, scratch))
}
