//! Nonblocking producers and one bounded, best-effort database sink per service.
use crate::{
    clock::RuntimeClock,
    ids::{BootId, StoreEpoch, SubmissionId},
    observability::{Context, Event, Kind, Severity},
    ports::{Clock, Tick},
    storage::{self, input::Loaded},
};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::{self, Receiver, SyncSender},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use td_crypto::{Entropy, SystemEntropy};
use td_transport::refusals::Refusals;

const QUEUE: usize = 384;
const KINDS: usize = 29 + crate::performance::Phase::ALL.len();
pub struct Producer {
    sender: SyncSender<Event>,
    clock: Arc<RuntimeClock>,
    boot: BootId,
    generation: u64,
    minimum: Severity,
    next: [AtomicU64; KINDS],
    next_smtp_diagnostic: AtomicU64,
    refusals: Mutex<Refusals>,
    dropped: AtomicU64,
    failures: AtomicU64,
    degraded: AtomicBool,
}
pub struct Writer {
    receiver: Receiver<Event>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Status {
    pub dropped: u64,
    pub write_failures: u64,
    pub degraded: bool,
}
fn add(counter: &AtomicU64, count: u64) {
    let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
        Some(old.saturating_add(count))
    });
}
impl Producer {
    pub fn new(
        clock: Arc<RuntimeClock>,
        generation: u64,
        minimum: Severity,
    ) -> Result<(Self, Writer), crate::ports::Error> {
        let mut bytes = [0; 16];
        SystemEntropy::try_new()?.fill(&mut bytes)?;
        let (sender, receiver) = mpsc::sync_channel(QUEUE);
        Ok((
            Self {
                sender,
                clock,
                boot: BootId::from_bytes(bytes),
                generation,
                minimum,
                next: std::array::from_fn(|_| AtomicU64::new(0)),
                next_smtp_diagnostic: AtomicU64::new(1),
                refusals: Mutex::new(Refusals::default()),
                dropped: AtomicU64::new(0),
                failures: AtomicU64::new(0),
                degraded: AtomicBool::new(false),
            },
            Writer { receiver },
        ))
    }
    fn event(
        &self,
        kind: Kind,
        submission: Option<SubmissionId>,
        transaction: Option<crate::format::Sequence>,
    ) -> Event {
        Event {
            kind,
            context: Context {
                boot: self.boot,
                utc_ms: self.clock.sample().ok().map(|v| v.utc_ms),
                config_generation: self.generation,
                connection: None,
                request: None,
                transaction,
                submission,
            },
        }
    }
    /// One event per fixed code per minute, and for TLS one per peer as
    /// `Refusals` says. Correlation IDs never create buckets.
    pub fn emit(
        &self,
        kind: Kind,
        submission: Option<SubmissionId>,
        transaction: Option<crate::format::Sequence>,
    ) {
        if !self.admit(kind) {
            return;
        }
        self.send(self.event(kind, submission, transaction));
    }
    fn admit(&self, kind: Kind) -> bool {
        if rank(kind.severity()) < rank(self.minimum) {
            return false;
        }
        let Some(now) = self.clock.sample().ok().map(|v| v.monotonic.0) else {
            add(&self.dropped, 1);
            return false;
        };
        if let Kind::TlsFailed { peer, .. } = kind {
            // Never waited for: another refusal is being noted.
            let refusals = self.refusals.try_lock().ok();
            let named = refusals.and_then(|mut of| of.admit(peer, Tick(now)));
            if named.is_none() {
                add(&self.dropped, 1);
            }
            return named.is_some();
        }
        let Some(bucket) = self.next.get(bucket(kind)) else {
            add(&self.dropped, 1);
            return false;
        };
        let prior = bucket.load(Ordering::Relaxed);
        if now < prior
            || bucket
                .compare_exchange(
                    prior,
                    now.saturating_add(60_000),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_err()
        {
            add(&self.dropped, 1);
            return false;
        }
        true
    }
    fn send(&self, event: Event) {
        if self.sender.try_send(event).is_err() {
            add(&self.dropped, 1);
        }
    }
    /// One sampled rejection and at most five envelope companions share one ID.
    /// The group spends one rejection bucket; each queue loss is still counted.
    pub(crate) fn smtp_rejection(
        &self,
        reply: crate::smtp_session::Rejection,
        peer: std::net::IpAddr,
        envelope: Option<&crate::smtp_session::Envelope>,
    ) {
        let kind = Kind::SmtpRejected { reply, peer };
        if !self.admit(kind) {
            return;
        }
        let mut event = self.event(kind, None, None);
        let Some(envelope) = envelope else {
            self.send(event);
            return;
        };
        let Ok(id) =
            self.next_smtp_diagnostic
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                    value.checked_add(1)
                })
        else {
            // Never reuse a correlation identifier or suppress the refusal itself.
            add(&self.dropped, 1);
            self.send(event);
            return;
        };
        event.context.request = std::num::NonZeroU64::new(id);
        self.send(event);
        for index in std::iter::once(None).chain(
            (0..envelope
                .recipients
                .len()
                .min(crate::smtp_session::EnvelopeAddress::RECIPIENT_LIMIT))
                .map(Some),
        ) {
            if let Some(address) = crate::smtp_session::EnvelopeAddress::new(envelope, index) {
                event.kind = Kind::SmtpEnvelopeAddress { peer, address };
                self.send(event);
            } else {
                add(&self.dropped, 1);
            }
        }
    }
    pub fn performance_status(
        &self,
        output: &mut crate::bounded::TextBuffer<'_>,
    ) -> Result<(), crate::bounded::Error> {
        crate::performance::encode_status(
            output,
            self.boot,
            self.generation,
            self.clock.sample().ok().map(|time| time.utc_ms),
        )
    }
    pub fn writer_failed(&self) {
        add(&self.failures, 1);
        self.degraded.store(true, Ordering::Relaxed);
    }
    pub fn status(&self) -> Status {
        Status {
            dropped: self.dropped.load(Ordering::Relaxed),
            write_failures: self.failures.load(Ordering::Relaxed),
            degraded: self.degraded.load(Ordering::Relaxed),
        }
    }
}
fn bucket(kind: Kind) -> usize {
    match kind {
        Kind::SmtpRejected { .. } | Kind::SmtpEnvelopeAddress { .. } => 27,
        Kind::SmtpDataInterrupted { .. } => 28,
        Kind::Performance { phase, .. } => 29 + phase as usize,
        Kind::DeliveryNoticeDeferred { .. } => 25,
        Kind::RelayPollDeferred => 26,
        Kind::BootStarted => 0,
        Kind::ConfigActivated => 1,
        Kind::ListenerReady {
            protocol: crate::observability::Listener::Smtp,
        } => 2,
        Kind::ListenerReady {
            protocol: crate::observability::Listener::Jmap,
        } => 24,
        Kind::ConnectionOpened { .. } => 3,
        Kind::ConnectionClosed => 4,
        Kind::TlsEstablished { .. } => 5,
        Kind::TlsFailed { .. } => 6,
        Kind::MailAccepted { .. } => 7,
        Kind::AdmissionRefused { .. } => 8,
        Kind::MetadataCommitted => 9,
        Kind::WalCheckpointed => 10,
        Kind::RelayOutcome {
            outcome: crate::observability::Delivery::Accepted,
        } => 11,
        Kind::RelayOutcome {
            outcome: crate::observability::Delivery::Retry,
        } => 20,
        Kind::RelayOutcome {
            outcome: crate::observability::Delivery::PermanentFailure,
        } => 21,
        Kind::RelayOutcome {
            outcome: crate::observability::Delivery::Unknown,
        } => 22,
        Kind::AuthenticationFailed => 12,
        Kind::CertificateRenewed { .. } => 13,
        Kind::CertificateRenewalFailed => 14,
        Kind::LogSuppressed { .. } => 15,
        Kind::LogWriteFailed { .. } => 16,
        Kind::RelayConnectionFailed { .. } => 17,
        Kind::ServiceStopped { failed: false } => 18,
        Kind::ServiceStopped { failed: true } => 23,
        Kind::RelayStepFailed { .. } => 19,
    }
}
struct PerformanceSchedule {
    last: Instant,
    interval: Duration,
}
impl PerformanceSchedule {
    fn new(now: Instant) -> Self {
        Self {
            last: now,
            interval: Duration::from_secs(60),
        }
    }
    fn due(&mut self, now: Instant) -> bool {
        if now.saturating_duration_since(self.last) < self.interval {
            return false;
        }
        self.last = now;
        self.interval = Duration::from_secs(3600);
        true
    }
}

impl Writer {
    fn collect(&self, batch: &mut Vec<Event>, stopping: impl FnOnce() -> bool) -> bool {
        let stopping = stopping();
        while batch.len() < storage::logs::BATCH - 1 {
            match self.receiver.try_recv() {
                Ok(event) => batch.push(event),
                Err(_) => break,
            }
        }
        stopping
    }

    /// What was logged since the last call.
    #[cfg(test)]
    pub(crate) fn kinds(&self) -> Vec<Kind> {
        self.receiver.try_iter().map(|event| event.kind).collect()
    }

    /// No SQL or waiting occurs on producers. Failures drop this batch instead
    /// of replaying an uncertain commit or recursively logging into the sink.
    pub fn run(
        self,
        producer: &Producer,
        loaded: &Loaded,
        epoch: StoreEpoch,
        profile: &str,
        finished: &AtomicBool,
    ) {
        let mut batch = Vec::with_capacity(storage::logs::BATCH);
        let mut last_maintenance = None;
        let mut last_summary = None;
        let mut reported = 0;
        let mut performance_schedule = PerformanceSchedule::new(Instant::now());
        let mut observed =
            [crate::performance::Sample::default(); crate::performance::Phase::ALL.len()];
        loop {
            if performance_schedule.due(Instant::now()) {
                for (phase, prior) in crate::performance::Phase::ALL.iter().zip(&mut observed) {
                    if let Some(sample) = crate::performance::snapshot(*phase) {
                        if sample != *prior {
                            producer.emit(
                                Kind::Performance {
                                    phase: *phase,
                                    sample,
                                },
                                None,
                                None,
                            );
                            *prior = sample;
                        }
                    }
                }
            }
            let stopping = self.collect(&mut batch, || finished.load(Ordering::Acquire));
            let dropped = producer.dropped.load(Ordering::Relaxed);
            if rank(Severity::Warning) >= rank(producer.minimum)
                && dropped != reported
                && last_summary
                    .is_none_or(|last: Instant| last.elapsed() >= Duration::from_secs(60))
            {
                batch.push(producer.event(
                    Kind::LogSuppressed {
                        count: dropped,
                        saturated: dropped == u64::MAX,
                    },
                    None,
                    None,
                ));
                last_summary = Some(Instant::now());
            }
            if !batch.is_empty()
                || last_maintenance
                    .is_none_or(|last: Instant| last.elapsed() >= Duration::from_secs(60))
            {
                let result = storage::logs::append_loaded(
                    loaded,
                    Instant::now() + Duration::from_secs(2),
                    epoch,
                    profile,
                    &batch,
                );
                match result {
                    Ok(done) => {
                        producer
                            .degraded
                            .store(done.paused || done.suppressed > 0, Ordering::Relaxed);
                        // Database rate loss also persists in its global counter.
                        add(&producer.dropped, done.suppressed as u64);
                        if done.suppressed == 0
                            && batch
                                .iter()
                                .any(|event| matches!(event.kind, Kind::LogSuppressed { .. }))
                        {
                            reported = dropped;
                            last_summary = Some(Instant::now());
                        }
                    }
                    Err(_) => {
                        add(&producer.failures, 1);
                        add(&producer.dropped, batch.len() as u64);
                        producer.degraded.store(true, Ordering::Relaxed);
                    }
                }
                batch.clear();
                last_maintenance = Some(Instant::now());
            }
            if stopping {
                // A bounded final batch above; shutdown never waits for a full
                // backlog or an indefinitely unavailable diagnostic database.
                for _ in 0..QUEUE {
                    if self.receiver.try_recv().is_ok() {
                        add(&producer.dropped, 1);
                    } else {
                        break;
                    }
                }
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

fn rank(value: Severity) -> u8 {
    match value {
        Severity::Info => 0,
        Severity::Warning => 1,
        Severity::Error => 2,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
    use super::*;
    fn diagnostic_envelope() -> crate::smtp_session::Envelope {
        crate::smtp_session::Envelope {
            ehlo: "unlogged.example".into(),
            reverse_path: "".into(),
            recipients: (0..8)
                .map(|i| crate::smtp_session::Recipient {
                    account: crate::ids::AccountId::from_bytes([1; 16]),
                    address: format!("r{i}@example.test"),
                })
                .collect(),
            eight_bit: false,
            declared_bytes: None,
        }
    }
    #[test]
    fn data_envelope_group_is_correlated_bounded_and_sampled_together() {
        let (producer, writer) =
            Producer::new(Arc::new(RuntimeClock::new()), 7, Severity::Info).unwrap();
        let envelope = diagnostic_envelope();
        let reply =
            crate::smtp_session::Rejection::from_reply(b"554 5.6.0 Invalid message framing\r\n")
                .unwrap();
        let peer = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        for _ in 0..100 {
            producer.smtp_rejection(reply, peer, Some(&envelope));
        }
        let events: Vec<_> = writer.receiver.try_iter().collect();
        assert_eq!(events.len(), 6);
        assert_eq!(producer.status().dropped, 99);
        assert_eq!(events[0].kind, Kind::SmtpRejected { reply, peer });
        assert!(events[0].context.request.is_some());
        for (i, event) in events.iter().enumerate().skip(1) {
            assert_eq!(event.context, events[0].context);
            let Kind::SmtpEnvelopeAddress {
                address,
                peer: found,
            } = event.kind
            else {
                panic!("missing envelope");
            };
            assert_eq!(found, peer);
            assert_eq!(address.recipients(), 8);
            assert_eq!(address.index(), i.checked_sub(2).map(|n| n as u16));
            assert_eq!(
                address.text(),
                if i == 1 {
                    String::new()
                } else {
                    format!("r{}@example.test", i - 2)
                }
            );
        }
        producer.next[27].store(0, Ordering::Relaxed);
        producer.smtp_rejection(reply, peer, Some(&envelope));
        let second: Vec<_> = writer.receiver.try_iter().collect();
        assert_eq!(second.len(), 6);
        assert_ne!(second[0].context.request, events[0].context.request);
    }
    #[test]
    fn a_refused_tls_peer_is_named_with_the_reason_and_not_in_anothers_place() {
        let (producer, writer) =
            Producer::new(Arc::new(RuntimeClock::new()), 7, Severity::Info).unwrap();
        let refused = |last, reason| Kind::TlsFailed {
            protocol: crate::observability::Protocol::Smtp,
            peer: std::net::IpAddr::V4([192, 0, 2, last].into()),
            reason,
        };
        let first = refused(1, td_crypto::TlsError::Protocol);
        let second = refused(2, td_crypto::TlsError::Capacity);
        for _ in 0..3 {
            producer.emit(first, None, None);
            producer.emit(second, None, None);
        }
        let events: Vec<_> = writer.receiver.try_iter().map(|event| event.kind).collect();
        assert_eq!(events, [first, second]);
        assert_eq!(producer.status().dropped, 4);
    }
    #[test]
    fn data_envelope_queue_loss_severity_and_id_exhaustion_remain_observable() {
        let reply =
            crate::smtp_session::Rejection::from_reply(b"554 5.6.0 Invalid message framing\r\n")
                .unwrap();
        let peer = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let envelope = diagnostic_envelope();
        let (producer, writer) =
            Producer::new(Arc::new(RuntimeClock::new()), 1, Severity::Error).unwrap();
        producer.smtp_rejection(reply, peer, Some(&envelope));
        assert_eq!(writer.receiver.try_iter().count(), 0);
        let (producer, writer) =
            Producer::new(Arc::new(RuntimeClock::new()), 1, Severity::Info).unwrap();
        for _ in 0..QUEUE - 2 {
            producer.send(producer.event(Kind::BootStarted, None, None));
        }
        producer.smtp_rejection(reply, peer, Some(&envelope));
        assert_eq!(writer.receiver.try_iter().count(), QUEUE);
        assert_eq!(producer.status().dropped, 4);
        producer.next[27].store(0, Ordering::Relaxed);
        producer
            .next_smtp_diagnostic
            .store(u64::MAX, Ordering::Relaxed);
        producer.smtp_rejection(reply, peer, Some(&envelope));
        let remaining: Vec<_> = writer.receiver.try_iter().collect();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].context.request, None);
        assert_eq!(producer.status().dropped, 5);
    }
    #[test]
    fn performance_history_has_one_initial_snapshot_then_an_hourly_budget() {
        let now = Instant::now();
        let mut schedule = PerformanceSchedule::new(now);
        for seconds in 0..60 {
            assert!(!schedule.due(now + Duration::from_secs(seconds)));
        }
        assert!(schedule.due(now + Duration::from_secs(60)));
        for seconds in 60..3660 {
            assert!(!schedule.due(now + Duration::from_secs(seconds)));
        }
        assert!(schedule.due(now + Duration::from_secs(3660)));
        assert!(!schedule.due(now));
        assert!(!schedule.due(now + Duration::from_secs(3660)));
        // Missing many intervals emits once, never catches up a log flood.
        assert!(schedule.due(now + Duration::from_secs(86_400)));
        assert!(!schedule.due(now + Duration::from_secs(86_400)));
    }

    #[test]
    fn shutdown_publication_is_observed_before_the_final_drain() {
        let (producer, writer) =
            Producer::new(Arc::new(RuntimeClock::new()), 1, Severity::Info).unwrap();
        let mut batch = Vec::with_capacity(storage::logs::BATCH);
        let finished = AtomicBool::new(false);
        let stopping = writer.collect(&mut batch, || {
            // Deterministically publish the terminal event immediately before
            // the writer observes shutdown; draining earlier loses this event.
            producer.emit(Kind::ServiceStopped { failed: false }, None, None);
            finished.store(true, Ordering::Release);
            finished.load(Ordering::Acquire)
        });
        assert!(stopping);
        assert_eq!(batch.len(), 1);
        assert_eq!(
            batch.first().unwrap().kind,
            Kind::ServiceStopped { failed: false }
        );
    }
    #[test]
    fn fixed_buckets_ignore_attacker_identity_and_keep_severity_classes() {
        let (producer, writer) =
            Producer::new(Arc::new(RuntimeClock::new()), 7, Severity::Info).unwrap();
        for n in 0..10_000u128 {
            producer.emit(
                Kind::AuthenticationFailed,
                Some(SubmissionId::from_bytes(n.to_be_bytes())),
                None,
            );
        }
        assert_eq!(producer.status().dropped, 9_999);
        assert_eq!(writer.receiver.try_iter().count(), 1);
        for outcome in [
            crate::observability::Delivery::Accepted,
            crate::observability::Delivery::Retry,
            crate::observability::Delivery::PermanentFailure,
            crate::observability::Delivery::Unknown,
        ] {
            producer.emit(Kind::RelayOutcome { outcome }, None, None);
        }
        assert_eq!(writer.receiver.try_iter().count(), 4);
        assert!(std::mem::size_of::<Option<Event>>() <= 256);
    }
    #[test]
    fn performance_buckets_keep_each_phase_and_do_not_expand_with_counts() {
        let (producer, writer) =
            Producer::new(Arc::new(RuntimeClock::new()), 1, Severity::Info).unwrap();
        for phase in crate::performance::Phase::ALL {
            for n in 1..=100 {
                producer.emit(
                    Kind::Performance {
                        phase: *phase,
                        sample: crate::performance::Sample {
                            calls: n,
                            busy: n,
                            ..Default::default()
                        },
                    },
                    None,
                    None,
                );
            }
        }
        let events: Vec<_> = writer.receiver.try_iter().collect();
        assert_eq!(events.len(), crate::performance::Phase::ALL.len());
        assert_eq!(
            producer.status().dropped,
            99 * crate::performance::Phase::ALL.len() as u64
        );
        for (event, phase) in events.iter().zip(crate::performance::Phase::ALL) {
            assert!(
                matches!(event.kind, Kind::Performance { phase: found, sample } if found == *phase && sample.calls == 1 && sample.busy == 1)
            );
        }
    }

    #[test]
    fn severity_queue_disconnect_and_saturated_loss_are_observable() {
        let (producer, writer) =
            Producer::new(Arc::new(RuntimeClock::new()), 1, Severity::Warning).unwrap();
        producer.emit(Kind::BootStarted, None, None);
        assert!(writer.receiver.try_recv().is_err());
        assert_eq!(producer.status().dropped, 0);
        for _ in 0..QUEUE {
            producer
                .sender
                .try_send(producer.event(Kind::AuthenticationFailed, None, None))
                .unwrap();
        }
        producer.emit(Kind::AuthenticationFailed, None, None);
        assert_eq!(producer.status().dropped, 1);
        drop(writer);
        producer.emit(Kind::CertificateRenewalFailed, None, None);
        assert_eq!(producer.status().dropped, 2);
        producer.dropped.store(u64::MAX - 1, Ordering::Relaxed);
        add(&producer.dropped, 7);
        assert_eq!(producer.status().dropped, u64::MAX);
        producer.writer_failed();
        assert!(producer.status().degraded);
        assert_eq!(producer.status().write_failures, 1);
    }
}
