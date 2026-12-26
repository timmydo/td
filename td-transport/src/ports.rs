//! Synchronous transport contracts. Callers own scheduling and admission.
use std::io::ErrorKind;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Capacity,
    Quota,
    Busy,
    Deadline,
    NotFound,
    Forbidden,
    Invalid,
    Corrupt,
    Conflict,
    HistoryLost,
    WriterStopped,
    /// The store is of another schema than this program.
    Schema,
    Entropy,
    Crypto,
    Tls,
    Dns,
    Io {
        kind: ErrorKind,
        os_code: Option<i32>,
    },
}
impl From<td_crypto::Error> for Error {
    fn from(error: td_crypto::Error) -> Self {
        match error {
            td_crypto::Error::Capacity => Self::Capacity,
            td_crypto::Error::Invalid => Self::Invalid,
            td_crypto::Error::Entropy => Self::Entropy,
            td_crypto::Error::Crypto => Self::Crypto,
        }
    }
}
impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io {
            kind: error.kind(),
            os_code: error.raw_os_error(),
        }
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "adapter failure: {self:?}")
    }
}
impl std::error::Error for Error {}

/// Monotonic milliseconds within one boot; never a persisted UTC timestamp.
pub use td_calendar::monotonic::Tick;
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Deadline(td_calendar::monotonic::Deadline);
impl Deadline {
    pub fn after(now: Tick, milliseconds: u64) -> Result<Self, Error> {
        td_calendar::monotonic::Deadline::after(now, milliseconds)
            .map(Self)
            .map_err(|_| Error::Invalid)
    }
    pub const fn tick(self) -> Tick {
        self.0.tick()
    }
    pub fn expired(self, now: Tick) -> bool {
        self.0.expired(now)
    }
}
impl From<Deadline> for td_calendar::monotonic::Deadline {
    fn from(deadline: Deadline) -> Self {
        deadline.0
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Time {
    pub utc_ms: i64,
    pub monotonic: Tick,
}
pub trait Clock: Send + Sync {
    fn sample(&self) -> Result<Time, Error>;
    /// Fresh tick in the same domain as sample; UTC is unnecessary for deadlines.
    fn monotonic(&self) -> Result<Tick, Error> {
        self.sample().map(|time| time.monotonic)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IoProgress {
    Bytes(usize),
    Pending,
    Closed,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlushProgress {
    Pending,
    Complete,
}
/// Nonblocking operation. Bytes(n) has 1 <= n <= slice.len(); empty input
/// returns Pending. Closed is EOF on read; write failure is an Error.
pub trait Transport: Send {
    fn read(&mut self, output: &mut [u8]) -> Result<IoProgress, Error>;
    fn write(&mut self, input: &[u8]) -> Result<IoProgress, Error>;
    /// Drain adapter-owned output (including TLS records), not peer receipt.
    fn flush(&mut self) -> Result<FlushProgress, Error>;
    /// Send orderly closure, including close_notify; may need more progress.
    fn close(&mut self) -> Result<FlushProgress, Error>;
    /// Immediately fence I/O and drop buffered output; cancellation uses this.
    fn abort(&mut self);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parser_deadline_keeps_the_exact_transport_cap() -> Result<(), Error> {
        let deadline = Deadline::after(Tick(u64::MAX - 10), 10)?;
        let parser: td_calendar::monotonic::Deadline = deadline.into();
        assert_eq!(parser.tick(), deadline.tick());
        assert!(!parser.expired(Tick(u64::MAX - 1)));
        assert!(parser.expired(Tick(u64::MAX)));
        assert_eq!(Deadline::after(parser.tick(), 1), Err(Error::Invalid));
        Ok(())
    }
}
