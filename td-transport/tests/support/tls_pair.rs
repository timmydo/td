//! Reproducible clock and handshake driver shared by transport tests.
#![allow(clippy::unwrap_used, clippy::panic)]
use crate::{
    ports::{Clock, Error, Tick, Time, Transport},
    tls_io::{TlsIo, TlsWireStorage},
};
use std::sync::{
    atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
    Arc,
};
use td_crypto::PeerEvidence;

pub(crate) struct TestClock {
    pub(crate) utc: AtomicI64,
    pub(crate) tick: AtomicU64,
    pub(crate) fail: AtomicBool,
}
impl TestClock {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            utc: AtomicI64::new(1_800_000_000_000),
            tick: AtomicU64::new(0),
            fail: AtomicBool::new(false),
        })
    }
}
impl Clock for TestClock {
    fn sample(&self) -> Result<Time, Error> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(Error::Busy);
        }
        Ok(Time {
            utc_ms: self.utc.load(Ordering::SeqCst),
            monotonic: Tick(self.tick.load(Ordering::SeqCst)),
        })
    }
}

pub(crate) fn handshakes<L: Transport, R: Transport, B: TlsWireStorage, C: TlsWireStorage>(
    client: &mut TlsIo<L, B>,
    server: &mut TlsIo<R, C>,
) {
    for _ in 0..100_000 {
        let left = client.handshake().unwrap();
        let right = server.handshake().unwrap();
        if let (Some(left), Some(right)) = (left, right) {
            assert_eq!(left.peer, PeerEvidence::VerifiedServerName);
            assert_eq!(right.peer, PeerEvidence::Unauthenticated);
            return;
        }
    }
    panic!("bounded pipes did not complete the handshake");
}
