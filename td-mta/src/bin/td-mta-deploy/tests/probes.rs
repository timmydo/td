#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

use super::*;
use std::net::TcpListener;
use td_crypto::{IdentitySelection, ServerConfig, ServerIdentity};
use td_mta::ports::{Error, Time};

use crate::tls_fixture::ServerPems;

const FAKE_NOW: i64 = 1_800_000_000_000;
const TEST_LIMIT: Duration = Duration::from_secs(6);
static FIXTURE_ADMISSION: Alloc = Alloc::UNLIMITED;
const NAME: &str = "mx.example.org";

struct FixtureClock(RuntimeClock);
impl Clock for FixtureClock {
    fn sample(&self) -> Result<Time, Error> {
        Ok(Time {
            monotonic: self.0.monotonic()?,
            utc_ms: FAKE_NOW,
        })
    }
}

struct Fixture {
    clock: Arc<dyn Clock>,
    roots: TrustStore,
    identity: Arc<ServerIdentity>,
}

impl Fixture {
    fn new() -> R<Self> {
        let pems = ServerPems::new(NAME)?;
        let identity = ServerIdentity::from_pem(
            &pems.chain,
            &pems.key,
            &[NAME],
            Some((FAKE_NOW / 1000) as u64),
        )?;
        Ok(Self {
            clock: Arc::new(FixtureClock(RuntimeClock::new())),
            roots: TrustStore::from_pem(&pems.root)?,
            identity: Arc::new(identity),
        })
    }

    fn exchange(
        &self,
        protocol: TlsProtocol,
        reply: &'static [u8],
        trusted: bool,
    ) -> R<(R<()>, R<()>)> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        let public = TrustStore::public_roots()?;
        let client = Listener::new(
            &FIXTURE_ADMISSION,
            protocol,
            address,
            if trusted { &self.roots } else { &public },
            self.clock.clone(),
            NAME,
        )?;
        let clock = self.clock.clone();
        let config = Arc::new(ServerConfig::new(
            std::slice::from_ref(&self.identity),
            protocol,
            if protocol == TlsProtocol::Smtp {
                IdentitySelection::MatchPresentName
            } else {
                IdentitySelection::RequiredName
            },
            None,
            Arc::new(ClockHandle::new(TlsClockSource::new(clock.clone()))),
        )?);
        let server = thread::spawn(move || -> R<()> {
            let mut tcp = TcpTransport::from_stream(listener.accept()?.0)?;
            let end = Instant::now() + TEST_LIMIT;
            let deadline = Deadline::after(clock.monotonic()?, TEST_LIMIT.as_millis() as u64)?;
            if protocol == TlsProtocol::Smtp {
                write(&mut tcp, b"220 fixture ESMTP\r\n", end)?;
                expect_line(&mut tcp, b"EHLO probe.invalid\r\n", end)?;
                write(&mut tcp, b"250-fixture\r\n250 STARTTLS\r\n", end)?;
                expect_line(&mut tcp, b"STARTTLS\r\n", end)?;
                write(&mut tcp, b"220 Ready for TLS\r\n", end)?;
            }
            let mut input = [0; TLS_WIRE_BYTES];
            let mut output = [0; TLS_WIRE_BYTES];
            let mut tls = TlsIo::new(
                tcp,
                TlsSession::server(config)?,
                clock,
                deadline,
                deadline,
                &mut input,
                &mut output,
            )
            .map_err(|_| "server TLS setup")?;
            while tls.handshake()?.is_none() {
                pause(end)?;
            }
            if protocol == TlsProtocol::Smtp {
                expect_line(&mut tls, b"EHLO probe.invalid\r\n", end)?;
                write(&mut tls, reply, end)?;
                if reply.starts_with(b"250 ") {
                    expect_line(&mut tls, b"QUIT\r\n", end)?;
                    write(&mut tls, b"221 Goodbye\r\n", end)?;
                }
            } else {
                for header in [
                    b"GET /.well-known/jmap HTTP/1.1\r\n".as_slice(),
                    b"Host: mx.example.org\r\n",
                    b"Connection: close\r\n",
                    b"\r\n",
                ] {
                    expect_line(&mut tls, header, end)?;
                }
                write(&mut tls, reply, end)?;
            }
            Ok(())
        });
        let result = client.probe(TEST_LIMIT);
        Ok((
            result,
            server.join().map_err(|_| "listener fixture panicked")?,
        ))
    }
}

fn expect_line(transport: &mut impl Transport, expected: &[u8], end: Instant) -> R<()> {
    let mut buffer = [0; 1024];
    let n = line(transport, end, &mut buffer)?;
    require(
        &buffer[..n] == expected,
        "unexpected listener probe request",
    )
}

#[test]
fn authenticated_starttls_requires_a_second_ehlo() -> R<()> {
    let fixture = Fixture::new()?;
    let (client, server) = fixture.exchange(TlsProtocol::Smtp, b"250 fixture\r\n", true)?;
    client?;
    server?;
    let (client, server) = fixture.exchange(TlsProtocol::Smtp, b"421 unavailable\r\n", true)?;
    assert!(client.is_err());
    server
}

#[test]
fn jmap_requires_the_authentication_challenge_over_verified_tls() -> R<()> {
    let fixture = Fixture::new()?;
    for (reply, success) in [
        (b"HTTP/1.1 401 Unauthorized\r\n".as_slice(), true),
        (b"HTTP/1.1 200 OK\r\n", false),
        (b"garbage 401\r\n", false),
    ] {
        let (client, server) = fixture.exchange(TlsProtocol::Http1, reply, true)?;
        server?;
        assert_eq!(client.is_ok(), success, "{client:?}");
    }
    let (client, server) =
        fixture.exchange(TlsProtocol::Http1, b"HTTP/1.1 401 Unauthorized\r\n", false)?;
    assert!(client.is_err() && server.is_err());
    Ok(())
}

#[test]
fn stalled_smtp_greeting_exhausts_the_probe_budget() -> R<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let f = Fixture::new()?;
    let client = Listener::new(
        &FIXTURE_ADMISSION,
        TlsProtocol::Smtp,
        listener.local_addr()?,
        &f.roots,
        f.clock,
        NAME,
    )?;
    // The kernel accepts the connection but no peer ever sends its greeting.
    let start = Instant::now();
    let result = client.probe(Duration::from_millis(25));
    require(
        result
            .err()
            .is_some_and(|e| e.to_string() == "listener probe timeout"),
        "missing probe timeout",
    )?;
    assert!(start.elapsed() < TEST_LIMIT);
    Ok(())
}

fn staged_probe(
    admission: &Alloc,
    name: &str,
    _: &str,
) -> R<impl Fn(Duration) -> R<()> + Send + 'static> {
    let name = td_alloc::string_in(admission, name)?;
    Ok(move |_| {
        assert!(matches!(name.as_str(), "smtp" | "jmap"));
        Ok(())
    })
}
#[test]
fn finite_setup_refuses_before_starting_a_partial_listener_set() -> R<()> {
    for attempts in 0..3 {
        let budget = Budget::new(SAMPLE_BYTES)?;
        let admission = Alloc::new(attempts);
        let result = Probes::new(&admission, &budget, NAME).and_then(|mut probes| {
            let result = probes.start_with(&admission, false, staged_probe);
            assert!(probes.threads.iter().all(Option::is_none));
            assert_eq!(probes.samples()?.iter().count(), 0);
            result
        });
        assert!(result.is_err_and(|e| crate::common::allocation_error(&*e)));
        assert_eq!(budget.used(), Budget::metadata_bytes());
    }
    Ok(())
}
#[test]
fn held_sample_bytes_refuse_before_workers_start_and_release_on_drop() -> R<()> {
    let budget = Budget::with_reservation_limit(SAMPLE_BYTES, SAMPLE_ALLOCATIONS)?;
    let admission = Alloc::new(64);
    td_alloc::with_reservation_limit(0, || -> R<()> {
        let mut probes = Probes::new(&admission, &budget, NAME)?;
        let control = budget.used();
        let mut ready = |_: &Alloc, name: &str, _: &str| {
            let smtp = name == "smtp";
            Ok(move |_: Duration| -> R<()> { require(smtp, "needs readiness") })
        };
        assert!(probes
            .start_with(&admission, true, &mut ready)
            .is_err_and(|e| e.to_string() == "needs readiness"));
        assert_eq!(budget.used(), control);
        let held =
            budget.charge(budget.limit() - control - SAMPLE_LIMIT * size_of::<(f64, bool)>())?;
        let pressure = budget.used();
        let err = probes
            .start_with(&admission, false, staged_probe)
            .unwrap_err();
        assert_eq!(err.downcast_ref(), Some(&td_alloc::BudgetError::Limit));
        assert_eq!(budget.used(), pressure);
        assert!(probes.samples()?.iter().next().is_none());
        assert!(probes.threads.iter().all(Option::is_none));
        drop(held);
        probes.start_with(&admission, false, staged_probe)?;
        assert_eq!(probes.samples()?.iter().count(), PROBES.len());
        assert!(probes.start_with(&admission, false, staged_probe).is_err());
        drop(probes);
        assert_eq!(budget.used(), Budget::metadata_bytes());
        Ok(())
    })
}

#[test]
fn finite_probe_allocations_preserve_receipts_and_record_order() -> R<()> {
    let tmp = td_fs::TempDir::new("probe-receipt-allowance")?;
    let path = tmp.path().join("samples");
    std::fs::write(&path, "prior")?;
    td_alloc::with_reservation_limit(0, || -> R<()> {
        for attempts in 0..3 {
            let budget = Budget::with_reservation_limit(SAMPLE_BYTES, attempts)?;
            let admission = Alloc::new(64);
            let result = Probes::new(&admission, &budget, NAME)
                .and_then(|mut probes| probes.start_with(&admission, false, staged_probe));
            assert_eq!(
                result.unwrap_err().downcast_ref(),
                Some(&td_alloc::BudgetError::Allocation)
            );
            assert_eq!(budget.used(), Budget::metadata_bytes());
        }
        let budget = Budget::with_reservation_limit(SAMPLE_BYTES, 3)?;
        let admission = Alloc::new(64);
        let mut probes = Probes::new(&admission, &budget, NAME)?;
        probes.start_with(&admission, false, staged_probe)?;
        probes.stop();
        for (i, row) in probes.records.data.lock().unwrap().iter_mut().enumerate() {
            let row = row.as_mut().unwrap();
            row.clear();
            row.push_within_capacity((i as f64, true)).unwrap();
            row.push_within_capacity((1.25, false)).unwrap();
            row.push_within_capacity((f64::NAN, false)).unwrap();
        }
        crate::tests::admitted(|admission| {
            probes.finish(admission, &path).inspect_err(|_| {
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "prior");
                assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
            })
        });
        assert_eq!(
            std::fs::read_to_string(path)?,
            "{\"smtp\":[[0.0,true],[1.25,false],[null,false]],\"jmap\":[[1.0,true],[1.25,false],[null,false]]}\n"
        );
        Ok(())
    })
}
