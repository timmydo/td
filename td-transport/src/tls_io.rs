//! Bounded TLS wire progress over an exclusively owned transport.
//! Policy authorization and pool leases belong to the admitting factory.
use crate::ports::{Clock, Deadline, Error, FlushProgress, IoProgress, Transport};
use std::{io::ErrorKind, ops::DerefMut, sync::Arc};
use td_crypto::{HandshakeInfo, TlsError, TlsPhase, TlsProgress, TlsSession};

pub const TLS_WIRE_BYTES: usize = 18_437;
const PLAIN_BYTES: usize = 16 * 1024;

mod sealed {
    pub trait Buffer {}
    impl Buffer for &mut [u8; super::TLS_WIRE_BYTES] {}
    impl Buffer for Box<[u8; super::TLS_WIRE_BYTES]> {}
}

/// Exactly one fixed reservation, either borrowed or allocated before admission.
/// Sealed to standard storage whose access cannot allocate or run callbacks.
pub trait TlsWireStorage: sealed::Buffer + DerefMut<Target = [u8; TLS_WIRE_BYTES]> + Send {}
impl TlsWireStorage for &mut [u8; TLS_WIRE_BYTES] {}
impl TlsWireStorage for Box<[u8; TLS_WIRE_BYTES]> {}

/// Construction has already aborted both handles. Recover both reservations
/// with into_buffers for pool reuse. Drop frees owned arrays, never returns them.
pub struct TlsIoRefusal<B: TlsWireStorage> {
    error: Error,
    input: B,
    output: B,
}

impl<B: TlsWireStorage> TlsIoRefusal<B> {
    pub const fn error(&self) -> Error {
        self.error
    }

    pub fn into_buffers(self) -> (B, B) {
        (self.input, self.output)
    }
}

impl<B: TlsWireStorage> std::fmt::Debug for TlsIoRefusal<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsIoRefusal")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

/// One connection and two caller-reserved ciphertext buffers. Raw handshake
/// evidence carries no application authorization.
pub struct TlsIo<T: Transport, B: TlsWireStorage> {
    transport: T,
    session: TlsSession,
    clock: Arc<dyn Clock>,
    deadline: Deadline,
    handshake_deadline: Deadline,
    input: Option<B>,
    input_used: usize,
    input_target: usize,
    output: Option<B>,
    output_start: usize,
    output_end: usize,
    output_target: usize,
    network_eof: bool,
    ready: bool,
    write_closed: bool,
    failure: Option<Error>,
    wire_turn: WireTurn,
}

#[derive(Clone, Copy, Default)]
pub struct WireTurn {
    pub read_blocked: bool,
    pub write_blocked: bool,
    pub moved: bool,
}
pub type BufferedState = (td_crypto::TlsStatus, usize, usize, usize, bool);

impl<T: Transport, B: TlsWireStorage> TlsIo<T, B> {
    /// Consume a handshaking session and transport. Deadlines are absolute and
    /// cannot be renewed. Refusal aborts both handles and returns both buffers.
    pub fn new(
        mut transport: T,
        mut session: TlsSession,
        clock: Arc<dyn Clock>,
        deadline: Deadline,
        handshake_deadline: Deadline,
        input: B,
        output: B,
    ) -> Result<Self, TlsIoRefusal<B>> {
        let admitted =
            if session.status().phase != TlsPhase::Handshaking || handshake_deadline > deadline {
                Err(Error::Invalid)
            } else {
                check_deadlines(clock.as_ref(), deadline, Some(handshake_deadline))
            };
        if let Err(error) = admitted {
            session.abort();
            transport.abort();
            return Err(TlsIoRefusal {
                error,
                input,
                output,
            });
        }
        Ok(Self {
            transport,
            session,
            clock,
            deadline,
            handshake_deadline,
            input: Some(input),
            input_used: 0,
            input_target: 5,
            output: Some(output),
            output_start: 0,
            output_end: 0,
            output_target: 5,
            network_eof: false,
            ready: false,
            write_closed: false,
            failure: None,
            wire_turn: WireTurn::default(),
        })
    }

    /// Progress at most one input and one output record. Finished is exposed
    /// only after the local handshake flight has drained through the transport.
    pub fn handshake(&mut self) -> Result<Option<HandshakeInfo>, Error> {
        self.run(|connection| {
            connection.step()?;
            if connection.session.status().handshake.is_some() && connection.flushed()? {
                connection.ready = true;
            }
            Ok(connection.evidence())
        })
    }

    /// A caller may shorten the original absolute cap, never renew it.
    pub fn handshake_before(&mut self, deadline: Deadline) -> Result<Option<HandshakeInfo>, Error> {
        self.handshake_deadline = self.handshake_deadline.min(deadline);
        self.handshake()
    }

    /// Cached cryptographic evidence, cleared on local failure. The admitting
    /// owner must separately check current policy, gateway pins and peer address.
    pub fn evidence(&self) -> Option<HandshakeInfo> {
        if self.ready && self.failure.is_none() {
            self.session.status().handshake
        } else {
            None
        }
    }

    /// Abort and return the reserved buffers for another connection. Their
    /// bytes are not erased; only the next owner's logical lengths matter.
    pub fn into_buffers(mut self) -> Result<(B, B), Error> {
        self.abort();
        let input = self.input.take().ok_or(Error::Invalid)?;
        let output = self.output.take().ok_or(Error::Invalid)?;
        Ok((input, output))
    }

    pub fn begin_turn(&mut self) -> BufferedState {
        self.wire_turn = WireTurn::default();
        self.buffered_state()
    }
    pub fn wire_turn(&self, before: BufferedState) -> WireTurn {
        WireTurn {
            moved: self.wire_turn.moved || self.buffered_state() != before,
            ..self.wire_turn
        }
    }

    /// Local changes can enable the next driver poll without socket readiness.
    fn buffered_state(&self) -> BufferedState {
        (
            self.session.status(),
            self.input_used,
            self.output_start,
            self.output_end,
            self.network_eof,
        )
    }

    /// Why TLS ended, once an operation has failed with `Error::Tls`. A record
    /// whose header the session was not shown is the protocol's fault too. A
    /// peer that only leaves is refused by nobody, and has no reason here.
    pub fn refusal(&self) -> Option<TlsError> {
        if self.failure != Some(Error::Tls) {
            return None;
        }
        Some(match self.session.status().error {
            Some(TlsError::Invalid) | None => TlsError::Protocol,
            Some(error) => error,
        })
    }

    fn check_deadline(&self, handshaking: bool) -> Result<(), Error> {
        check_deadlines(
            self.clock.as_ref(),
            self.deadline,
            handshaking.then_some(self.handshake_deadline),
        )
    }

    fn fail(&mut self, error: Error) -> Error {
        let error = *self.failure.get_or_insert(error);
        self.session.abort();
        self.transport.abort();
        self.ready = false;
        self.input_used = 0;
        self.input_target = 5;
        self.output_start = 0;
        self.output_end = 0;
        self.output_target = 5;
        error
    }

    fn run<R>(&mut self, work: impl FnOnce(&mut Self) -> Result<R, Error>) -> Result<R, Error> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        let handshaking = !self.ready;
        let result = (|| {
            self.check_deadline(handshaking)?;
            // Refresh clock/key health even when only a retained socket tail moves.
            self.session
                .drain_ciphertext(&mut [])
                .map_err(|_| Error::Tls)?;
            let result = work(self)?;
            self.check_deadline(handshaking)?;
            self.session
                .drain_ciphertext(&mut [])
                .map_err(|_| Error::Tls)?;
            Ok(result)
        })();
        result.map_err(|error| self.fail(error))
    }

    fn step(&mut self) -> Result<(), Error> {
        self.send_record()?;
        self.receive_record()
    }

    fn flushed(&mut self) -> Result<bool, Error> {
        if self.output_end != 0 || self.session.status().ciphertext_pending != 0 {
            return Ok(false);
        }
        Ok(self.transport.flush()? == FlushProgress::Complete)
    }

    fn send_record(&mut self) -> Result<(), Error> {
        if self.output_end == 0 && self.session.status().ciphertext_pending == 0 {
            return Ok(());
        }
        if self.output_end < 5 {
            self.drain_output()?;
            if self.output_end < 5 {
                return Ok(());
            }
            self.output_target = record_length(self.output.as_deref().ok_or(Error::Invalid)?)?;
        }
        if self.output_end < self.output_target {
            self.drain_output()?;
            if self.output_end < self.output_target {
                return Ok(());
            }
        }
        // A TLS record can exceed the socket chunk by its framing bytes.
        // Finish that tail without imposing another scheduler tick.
        for _ in 0..2 {
            let tail = self
                .output
                .as_deref()
                .ok_or(Error::Invalid)?
                .get(self.output_start..self.output_end)
                .ok_or(Error::Invalid)?;
            match self.transport.write(tail)? {
                IoProgress::Bytes(count) if count > 0 && count <= tail.len() => {
                    self.wire_turn.moved = true;
                    self.output_start =
                        self.output_start.checked_add(count).ok_or(Error::Invalid)?;
                    if self.output_start == self.output_end {
                        self.output_start = 0;
                        self.output_end = 0;
                        self.output_target = 5;
                        return Ok(());
                    }
                }
                IoProgress::Pending => {
                    self.wire_turn.write_blocked = true;
                    return Ok(());
                }
                _ => return Err(Error::Invalid),
            }
        }
        Ok(())
    }

    fn drain_output(&mut self) -> Result<(), Error> {
        let remaining = self
            .output
            .as_deref_mut()
            .ok_or(Error::Invalid)?
            .get_mut(self.output_end..self.output_target)
            .ok_or(Error::Invalid)?;
        let count = self
            .session
            .drain_ciphertext(remaining)
            .map_err(|_| Error::Tls)?;
        if count == 0 || count > remaining.len() {
            return Err(Error::Tls);
        }
        self.output_end = self.output_end.checked_add(count).ok_or(Error::Invalid)?;
        Ok(())
    }

    fn receive_record(&mut self) -> Result<(), Error> {
        if self.network_eof || self.session.status().plaintext_pending != 0 {
            return Ok(());
        }
        // One record per turn; a complete header may immediately admit its
        // payload read without waiting for another scheduler tick.
        for _ in 0..2 {
            if self.input_used == self.input_target {
                break;
            }
            let remaining = self
                .input
                .as_deref_mut()
                .ok_or(Error::Invalid)?
                .get_mut(self.input_used..self.input_target)
                .ok_or(Error::Invalid)?;
            match self.transport.read(remaining)? {
                IoProgress::Bytes(count) if count > 0 && count <= remaining.len() => {
                    self.wire_turn.moved = true;
                    self.input_used = self.input_used.checked_add(count).ok_or(Error::Invalid)?;
                }
                IoProgress::Pending => {
                    self.wire_turn.read_blocked = true;
                    return Ok(());
                }
                IoProgress::Closed => {
                    // Without close_notify the transport ended, not TLS.
                    if self.input_used != 0 || self.session.transport_eof().is_err() {
                        return Err(Error::Io {
                            kind: ErrorKind::UnexpectedEof,
                            os_code: None,
                        });
                    }
                    self.network_eof = true;
                    return Ok(());
                }
                _ => return Err(Error::Invalid),
            }
            if self.input_used < self.input_target {
                return Ok(());
            }
            if self.input_target == 5 {
                self.input_target = record_length(self.input.as_deref().ok_or(Error::Invalid)?)?;
            }
        }
        if self.input_used < self.input_target {
            return Ok(());
        }
        let wire = self
            .input
            .as_deref()
            .ok_or(Error::Invalid)?
            .get(..self.input_used)
            .ok_or(Error::Invalid)?;
        match self
            .session
            .receive_record(wire, self.output_end != 0)
            .map_err(|_| Error::Tls)?
        {
            TlsProgress::Bytes(count) if count == wire.len() => {
                self.input_used = 0;
                self.input_target = 5;
                Ok(())
            }
            TlsProgress::Blocked(_) => Ok(()),
            _ => Err(Error::Tls),
        }
    }
}

impl<T: crate::transport::Socket, B: TlsWireStorage> TlsIo<T, B> {
    pub fn socket(&self) -> Result<crate::readiness_sys::Connected<'_>, Error> {
        self.transport.connected()
    }
}

impl<B: TlsWireStorage> TlsIo<crate::transport::TcpTransport, B> {
    /// Wait for more wire bytes only after an operational read reported Pending.
    /// Buffered TLS work must run before waiting on the socket.
    pub fn wait_input(&mut self, until: std::time::Instant) -> Result<bool, Error> {
        let result = (|| {
            self.check_deadline(!self.ready)?;
            let status = self.session.status();
            if status.plaintext_pending != 0
                || status.ciphertext_pending != 0
                || self.output_end != 0
                || status.read_closed
                || self.input_used >= self.input_target
            {
                return Ok(false);
            }
            self.transport.wait_readable_slice(until)?;
            self.check_deadline(!self.ready)?;
            Ok(true)
        })();
        result.map_err(|error| self.fail(error))
    }

    /// Only socket WouldBlock establishes an idle HTTP boundary. Never consume
    /// a protocol-only TLS record that could hide already queued response bytes.
    pub fn idle_boundary(&mut self) -> Result<bool, Error> {
        self.run(|connection| {
            let status = connection.session.status();
            if !connection.ready
                || status.phase != TlsPhase::Open
                || status.plaintext_pending != 0
                || status.ciphertext_pending != 0
                || connection.input_used != 0
                || connection.output_end != 0
            {
                return Ok(false);
            }
            connection.transport.idle_boundary()
        })
    }

    /// Wait only when the next handshake turn needs new wire input.
    pub fn wait_handshake_input(&mut self, until: std::time::Instant) -> Result<bool, Error> {
        let result = (|| {
            self.check_deadline(true)?;
            let status = self.session.status();
            if status.handshake.is_some()
                || status.plaintext_pending != 0
                || status.ciphertext_pending != 0
                || self.output_end != 0
            {
                return Ok(false);
            }
            self.transport.wait_readable_slice(until)?;
            self.check_deadline(true)?;
            Ok(true)
        })();
        result.map_err(|error| self.fail(error))
    }
}

fn check_deadlines(
    clock: &dyn Clock,
    deadline: Deadline,
    handshake: Option<Deadline>,
) -> Result<(), Error> {
    let now = clock.sample()?.monotonic;
    if deadline.expired(now) || handshake.is_some_and(|cap| cap.expired(now)) {
        Err(Error::Deadline)
    } else {
        Ok(())
    }
}

fn record_length(header: &[u8]) -> Result<usize, Error> {
    let high = *header.get(3).ok_or(Error::Tls)?;
    let low = *header.get(4).ok_or(Error::Tls)?;
    let length = usize::from(u16::from_be_bytes([high, low]))
        .checked_add(5)
        .ok_or(Error::Tls)?;
    // Match the facade's strict outer bound, below its reserved capacity.
    if length >= TLS_WIRE_BYTES {
        return Err(Error::Tls);
    }
    Ok(length)
}

impl<T: Transport, B: TlsWireStorage> Transport for TlsIo<T, B> {
    fn read(&mut self, output: &mut [u8]) -> Result<IoProgress, Error> {
        if output.is_empty() {
            return Ok(IoProgress::Pending);
        }
        self.run(|connection| {
            connection.step()?;
            if !connection.ready {
                return Ok(IoProgress::Pending);
            }
            let count = output.len().min(PLAIN_BYTES);
            let output = output.get_mut(..count).ok_or(Error::Invalid)?;
            match connection
                .session
                .read_plaintext(output)
                .map_err(|_| Error::Tls)?
            {
                TlsProgress::Bytes(count) if count > 0 && count <= output.len() => {
                    Ok(IoProgress::Bytes(count))
                }
                TlsProgress::Blocked(_) => Ok(IoProgress::Pending),
                TlsProgress::Eof => Ok(IoProgress::Closed),
                _ => Err(Error::Tls),
            }
        })
    }

    fn write(&mut self, input: &[u8]) -> Result<IoProgress, Error> {
        if input.is_empty() {
            return Ok(IoProgress::Pending);
        }
        self.run(|connection| {
            if connection.session.status().write_closed {
                return Err(Error::Tls);
            }
            if !connection.ready
                || connection.output_end != 0
                || !connection.session.status().write_ready
            {
                connection.step()?;
                return Ok(IoProgress::Pending);
            }
            let input = input
                .get(..input.len().min(PLAIN_BYTES))
                .ok_or(Error::Invalid)?;
            match connection
                .session
                .queue_plaintext(input)
                .map_err(|_| Error::Tls)?
            {
                TlsProgress::Bytes(count) if count > 0 && count <= input.len() => {
                    connection.send_record()?;
                    Ok(IoProgress::Bytes(count))
                }
                TlsProgress::Blocked(_) => Ok(IoProgress::Pending),
                _ => Err(Error::Tls),
            }
        })
    }

    fn flush(&mut self) -> Result<FlushProgress, Error> {
        self.run(|connection| {
            connection.send_record()?;
            // A peer holding everything may close at once, and that is no
            // failure of this output. Reading is for output still held: it
            // keeps a peer that is itself blocked writing moving.
            if connection.flushed()? {
                return Ok(FlushProgress::Complete);
            }
            connection.receive_record()?;
            Ok(FlushProgress::Pending)
        })
    }

    fn close(&mut self) -> Result<FlushProgress, Error> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        if self.write_closed {
            return Ok(FlushProgress::Complete);
        }
        self.run(|connection| {
            connection.session.close().map_err(|_| Error::Tls)?;
            connection.step()?;
            if !connection.flushed()? {
                return Ok(FlushProgress::Pending);
            }
            if !connection.write_closed {
                if connection.transport.close()? == FlushProgress::Pending {
                    connection.wire_turn.write_blocked = true;
                    return Ok(FlushProgress::Pending);
                }
                connection.write_closed = true;
            }
            Ok(FlushProgress::Complete)
        })
    }

    fn abort(&mut self) {
        self.fail(Error::Invalid);
    }
}

impl<T: Transport, B: TlsWireStorage> Drop for TlsIo<T, B> {
    fn drop(&mut self) {
        self.abort();
    }
}

#[cfg(test)]
#[path = "tls_io_tests.rs"]
mod tests;
