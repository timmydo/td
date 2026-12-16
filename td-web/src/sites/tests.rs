#![allow(clippy::unwrap_used, clippy::panic)]

use super::*;
use frame::{Key, Kind};
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    thread,
    time::Duration,
};

fn pair() -> (UnixStream, UnixStream) {
    let (a, b) = UnixStream::pair().unwrap();
    for stream in [&a, &b] {
        stream.set_read_timeout(Some(frame::POLL)).unwrap();
        stream.set_write_timeout(Some(frame::POLL)).unwrap();
    }
    (a, b)
}

fn unused() -> Option<Connection> {
    Some(Connection::Mock(pair().0, true))
}
fn url() -> Url {
    Url::parse("https://example.org:8443/test").unwrap()
}
fn sibling(pool: &Pool) -> Document {
    pool.open_using(&Url::parse("https://EXAMPLE.org/").unwrap(), || {
        panic!("reopened same site")
    })
    .unwrap()
}

#[test]
fn scheme_and_host_share_process_and_display_drives_eviction() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<Document>();
    send_sync::<Pool>();
    let memory = Budget::new(1 << 20).unwrap();
    {
        let pool = Pool::new(&memory).unwrap();
        let open = |text| pool.open_using(&Url::parse(text).unwrap(), unused).unwrap();
        let first = pool.open_using(&url(), unused).unwrap();
        let second = sibling(&pool);
        assert_ne!(first.0.entry.id, second.0.entry.id);
        let other = open("http://example.org/");
        other.touch();
        let sub = open("https://sub.example.org/");
        sub.touch();
        let fourth = open("https://other.org/");
        fourth.touch();
        second.touch();
        let fifth = open("https://new.org/");
        assert!(!other.alive());
        assert!([&first, &second, &sub, &fourth, &fifth]
            .iter()
            .all(|d| d.alive()));
        let clone = pool.try_clone().unwrap();
        clone.reset();
        assert!([&first, &second, &sub, &fourth, &fifth]
            .iter()
            .all(|d| !d.alive()));
        clone.reap();
        assert!(pool.0.registry.lock().unwrap().sites.is_empty());
        assert!(open("https://example.org").alive());
    }
    assert_eq!(memory.used(), Budget::metadata_bytes());
}

#[test]
fn bounded_registry_reclaims_final_handle_only() {
    let memory = Budget::new(1 << 20).unwrap();
    let pool = Pool::new(&memory).unwrap();
    let first = pool.open_using(&url(), unused).unwrap();
    let clone = first.try_clone().unwrap();
    let mut docs = BudgetVec::new(&memory).unwrap();
    for _ in 1..DOCUMENTS {
        docs.try_push(sibling(&pool)).unwrap();
    }
    drop(first);
    pool.reap();
    assert!(pool.open_using(&url(), unused).is_none());
    drop(clone);
    assert!(sibling(&pool).alive());
}

struct Echo<'a>(&'a AtomicU64);
impl Handler for Echo<'_> {
    fn call(
        &mut self,
        doc: u64,
        request: &[u8],
        host: &mut ChildHost<'_>,
        reply: &mut BudgetVec<u8>,
    ) -> Option<()> {
        assert_eq!(host.budget().limit(), 128 << 20);
        assert!(!host.stopped().load(Ordering::Acquire));
        match request {
            b"spin" => {
                host.callback(b"started")?;
                let start = Instant::now();
                while !host.cancelled() && start.elapsed() < Duration::from_secs(3) {
                    thread::yield_now();
                }
            }
            b"fail" => return None,
            b"id" => reply.try_extend_from_slice(&doc.to_le_bytes()).ok()?,
            _ => {
                reply.try_extend_from_slice(host.callback(request)?).ok()?;
                reply.try_extend_from_slice(host.callback(b"!")?).ok()?;
            }
        }
        Some(())
    }
    fn release(&mut self, doc: u64) {
        self.0.store(doc, Ordering::Release)
    }
}

fn with_child(test: impl FnOnce(&Budget, &Pool, Document, &AtomicU64)) {
    let released = AtomicU64::new(0);
    let memory = Budget::new(4 << 20).unwrap();
    thread::scope(|scope| {
        let pool = Pool::new(&memory).unwrap();
        let (client, reader) = pair();
        let mut writer = reader.try_clone().unwrap();
        let handler = Echo(&released);
        scope.spawn(move || child::serve_parts(reader, &mut writer, handler, || {}).unwrap());
        let doc = pool
            .open_using(&url(), || Some(Connection::Mock(client, true)))
            .unwrap();
        test(&memory, &pool, doc, &released);
        pool.reset();
        pool.reap();
    });
    assert_eq!(memory.used(), Budget::metadata_bytes());
}

fn echo(query: &[u8], answer: &mut BudgetVec<u8>) -> Option<()> {
    answer.try_extend_from_slice(query).ok()
}

#[test]
fn callback_buffers_are_reused_and_document_release_is_acknowledged() {
    with_child(|memory, pool, doc, released| {
        let stop = AtomicBool::new(false);
        let other = sibling(pool);
        let id = doc.0.entry.id;
        let large = BudgetVec::filled(memory, 512 << 10, b'a').unwrap();
        let result = doc
            .call(&large, memory, &stop, |query, answer| {
                assert!(answer.is_empty());
                if query == b"!" {
                    assert!(answer.capacity() >= large.len())
                }
                assert!(other.call(b"id", memory, &stop, echo).is_none());
                echo(query, answer)
            })
            .unwrap();
        assert_eq!(result.split_last(), Some((&b'!', large.as_slice())));
        drop(doc);
        pool.reap();
        assert_eq!(released.load(Ordering::Acquire), id);
        let result = other.call(b"id", memory, &stop, echo).unwrap();
        assert_eq!(result.as_ref(), other.0.entry.id.to_le_bytes());
    })
}

#[test]
fn refusal_and_stop_in_a_callback_retire_only_the_caller() {
    with_child(|memory, pool, first, released| {
        let mut current = first;
        for mode in 0..3 {
            let stop = AtomicBool::new(false);
            let other = sibling(pool);
            let result = current.call(
                if mode == 0 { b"fail" } else { b"query" },
                memory,
                &stop,
                |_, _| {
                    if mode == 1 {
                        return None;
                    }
                    stop.store(true, Ordering::Release);
                    Some(())
                },
            );
            assert!(result.is_none());
            assert!(!current.alive());
            pool.reap();
            assert_eq!(released.load(Ordering::Acquire), current.0.entry.id);
            assert!(other.alive());
            current = other;
        }
    })
}

#[test]
fn stop_interrupts_a_running_realm_and_the_next_command_is_clean() {
    with_child(|memory, pool, doc, _| {
        let stop = AtomicBool::new(false);
        let ready = AtomicBool::new(false);
        let other = sibling(pool);
        thread::scope(|scope| {
            scope.spawn(|| {
                let start = Instant::now();
                while !ready.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(3) {
                    thread::yield_now()
                }
                thread::sleep(Duration::from_millis(100));
                stop.store(true, Ordering::Release);
            });
            assert!(doc
                .call(b"spin", memory, &stop, |_, _| {
                    ready.store(true, Ordering::Release);
                    Some(())
                })
                .is_none());
        });
        assert!(ready.load(Ordering::Acquire));
        assert!(!doc.alive());
        stop.store(false, Ordering::Release);
        assert!(other.call(b"id", memory, &stop, echo).is_some());
    })
}

#[test]
fn reset_during_callback_does_not_resume_old_code() {
    with_child(|memory, pool, doc, _| {
        let other = sibling(pool);
        let mut count = 0;
        let result = doc.call(b"abc", memory, &AtomicBool::new(false), |q, a| {
            count += 1;
            pool.reset();
            echo(q, a)
        });
        assert_eq!(count, 1);
        assert!(result.is_none());
        assert!(!other.alive());
        assert!(!doc.alive());
    })
}

fn broken_peer(reply: impl FnOnce(&mut UnixStream, Key) + Send) {
    thread::scope(|scope| {
        let memory = Budget::new(1 << 20).unwrap();
        let pool = Pool::new(&memory).unwrap();
        let (client, mut peer) = pair();
        let doc = pool
            .open_using(&url(), || Some(Connection::Mock(client, true)))
            .unwrap();
        let other = sibling(&pool);
        scope.spawn(move || {
            let head = frame::header(&mut peer, |_| Some(())).unwrap();
            assert_eq!(head.len, 0);
            reply(&mut peer, head.key);
        });
        assert!(doc
            .call(&[], &memory, &AtomicBool::new(false), |_, _| panic!(
                "unexpected callback"
            ))
            .is_none());
        assert!(!doc.alive());
        assert!(!other.alive());
    })
}

#[test]
fn wrong_site_reply_sequence_or_direction_drops_every_route() {
    broken_peer(|out, mut key| {
        key.doc += 1;
        frame::send(out, key, Kind::Callback(1), &[], || true).unwrap()
    });
    broken_peer(|out, mut key| {
        key.serial += 1;
        frame::send(out, key, Kind::Done, &[], || true).unwrap()
    });
    broken_peer(|out, key| frame::send(out, key, Kind::Callback(2), &[], || true).unwrap());
    broken_peer(|out, key| frame::send(out, key, Kind::Answer(1), &[], || true).unwrap());
    broken_peer(|out, key| {
        let mut header = [0; 32];
        frame::send(&mut header.as_mut_slice(), key, Kind::Done, &[], || true).unwrap();
        header
            .get_mut(28..)
            .unwrap()
            .copy_from_slice(&(MAX_BODY as u32 + 1).to_le_bytes());
        out.write_all(&header).unwrap();
    });
}

#[test]
fn late_stop_cannot_cancel_the_next_invocation() {
    let releases = AtomicU64::new(0);
    thread::scope(|scope| {
        let (mut client, reader) = pair();
        let mut writer = reader.try_clone().unwrap();
        scope.spawn(move || {
            child::serve_parts(reader, &mut writer, Echo(&releases), || {}).unwrap()
        });
        for serial in 1..=2 {
            let key = Key { doc: 7, serial };
            frame::send(&mut client, key, Kind::Call, b"id", || true).unwrap();
            let head = frame::header(&mut client, |_| Some(())).unwrap();
            assert_eq!(head.key, key);
            assert_eq!(head.kind, Kind::Done);
            let mut id = [0; 8];
            client.read_exact(&mut id).unwrap();
            assert_eq!(id, 7u64.to_le_bytes());
            frame::send(&mut client, key, Kind::Stop, &[], || true).unwrap();
        }
    })
}

#[test]
fn a_peer_sending_pulses_cannot_hold_the_renderer_after_stop() {
    thread::scope(|scope| {
        let memory = Budget::new(1 << 20).unwrap();
        let pool = Pool::new(&memory).unwrap();
        let (client, mut peer) = pair();
        let doc = pool
            .open_using(&url(), || Some(Connection::Mock(client, true)))
            .unwrap();
        let other = sibling(&pool);
        scope.spawn(move || {
            let key = frame::header(&mut peer, |_| Some(())).unwrap().key;
            frame::send(&mut peer, key, Kind::Callback(1), &[], || true).unwrap();
            let stop = frame::header(&mut peer, |_| Some(())).unwrap();
            assert_eq!(stop.key, key);
            assert_eq!(stop.kind, Kind::Stop);
            let start = Instant::now();
            loop {
                if frame::send(&mut peer, key, Kind::Pulse, &[], || true).is_none() {
                    break;
                }
                assert!(start.elapsed() < Duration::from_secs(5));
                thread::sleep(frame::POLL);
            }
        });
        assert!(doc
            .call(&[], &memory, &AtomicBool::new(false), |_, _| None)
            .is_none());
        assert!(!doc.alive());
        assert!(!other.alive());
    })
}

#[test]
fn frame_retains_partial_header_through_poll_and_refuses_unbudgeted_body() {
    use std::io::{self, ErrorKind};
    struct Fragments<'a>(&'a [u8], bool);
    impl Read for Fragments<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.1 = !self.1;
            if self.1 {
                return Err(io::Error::from(ErrorKind::TimedOut));
            }
            let n = out.len().min(3);
            self.0.read(out.get_mut(..n).unwrap())
        }
    }
    let mut raw = [0; 96];
    let key = Key {
        doc: u64::MAX,
        serial: 1 << 56,
    };
    frame::send(&mut raw.as_mut_slice(), key, Kind::Done, &[1; 64], || true).unwrap();
    let mut input = Fragments(&raw, false);
    let header = frame::header(&mut input, |_| Some(())).unwrap();
    assert_eq!(header.key, key);
    let memory = Budget::new(Budget::metadata_bytes() + 63).unwrap();
    let mut bytes = BudgetVec::new(&memory).unwrap();
    assert!(frame::body(&mut input, header.len, &mut bytes, |_| Some(())).is_none());
    assert_eq!(input.0.len(), 64);
}

#[test]
fn callback_unwind_cannot_strand_other_sites_across_a_privacy_change() {
    with_child(|memory, pool, doc, _| {
        let other = pool
            .open_using(&Url::parse("https://other.test").unwrap(), unused)
            .unwrap();
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            doc.call(b"query", memory, &AtomicBool::new(false), |_, _| {
                panic!("renderer callback unwound")
            })
        }))
        .is_err();
        assert!(unwound);
        assert!(!doc.alive());
        pool.reset();
        pool.reap();
        assert!(!other.alive());
        assert!(pool.0.registry.lock().unwrap().sites.is_empty());
        assert!(pool.open_using(&url(), unused).unwrap().alive());
    })
}

#[test]
fn opening_reserves_before_launch_and_reset_revokes_during_launch() {
    // Refuse each allocation of a new document in turn.
    for attempts in 0..12 {
        let Ok(memory) = Budget::with_reservation_limit(1 << 20, attempts) else {
            continue;
        };
        let Some(pool) = Pool::new(&memory) else {
            continue;
        };
        let mut ran = false;
        let opened = pool.open_using(&url(), || {
            ran = true;
            unused()
        });
        assert_eq!(opened.is_some(), ran);
    }
    let memory = Budget::new(1 << 20).unwrap();
    let pool = Pool::new(&memory).unwrap();
    assert!(pool
        .open_using(&url(), || {
            pool.reset();
            unused()
        })
        .is_none());
    assert!(pool.0.registry.lock().unwrap().sites.is_empty());
}

#[test]
fn background_call_cannot_save_an_undisplayed_site_from_eviction() {
    with_child(|memory, pool, doc, _| {
        let open = |s| pool.open_using(&Url::parse(s).unwrap(), unused).unwrap();
        let second = open("https://two.example");
        let third = open("https://three.example");
        let fourth = open("https://four.example");
        assert!(doc
            .call(b"abc", memory, &AtomicBool::new(false), |q, a| {
                pool.reap();
                echo(q, a)
            })
            .is_some());
        let fifth = open("https://five.example");
        assert!(!doc.alive());
        assert!([second, third, fourth, fifth].iter().all(Document::alive));
    });
}

#[test]
fn discard_late_body_without_needing_task_budget_or_losing_siblings() {
    thread::scope(|scope| {
        let memory = Budget::new(1 << 20).unwrap();
        let pool = Pool::new(&memory).unwrap();
        let (client, mut peer) = pair();
        let doc = pool
            .open_using(&url(), || Some(Connection::Mock(client, true)))
            .unwrap();
        let other = sibling(&pool);
        scope.spawn(move || {
            let key = frame::header(&mut peer, |_| Some(())).unwrap().key;
            frame::send(&mut peer, key, Kind::Callback(1), &[], || true).unwrap();
            assert_eq!(
                frame::header(&mut peer, |_| Some(())).unwrap().kind,
                Kind::Stop
            );
            frame::send(&mut peer, key, Kind::Done, &[0; 16 << 10], || true).unwrap();
        });
        let tiny = Budget::new(Budget::metadata_bytes()).unwrap();
        assert!(doc
            .call(&[], &tiny, &AtomicBool::new(false), |_, _| None)
            .is_none());
        assert!(!doc.alive());
        assert!(other.alive());
    })
}

#[test]
fn idle_exit_invalidates_siblings_and_readmission_replaces_the_site() {
    let b = Budget::new(1 << 20).unwrap();
    let pool = Pool::new(&b).unwrap();
    let one = pool.open_using(&url(), unused).unwrap();
    let two = sibling(&pool);
    let other = pool
        .open_using(&Url::parse("https://other.example/").unwrap(), unused)
        .unwrap();
    {
        let _busy = pool.0.lock().unwrap();
        assert!(one.resumable());
    }
    let exit = |doc: &Document| {
        let mut registry = pool.0.lock().unwrap();
        let site = registry
            .sites
            .iter_mut()
            .find(|site| BudgetShared::ptr_eq(&site.identity, &doc.0.identity))
            .unwrap();
        let Connection::Mock(_, running) = &mut site.connection else {
            panic!("expected mock site")
        };
        *running = false;
        assert!(doc.alive());
    };
    exit(&one);
    assert!(!one.resumable());
    assert!(!two.alive());
    let fresh = pool.open_using(&url(), unused).unwrap();
    assert!(fresh.resumable());
    exit(&fresh);
    let again = pool.open_using(&url(), unused).unwrap();
    assert!(!fresh.alive());
    assert!(again.resumable());
    assert!(other.resumable());
    assert!(!one.resumable());
    assert_eq!(pool.0.lock().unwrap().sites.len(), 2);
}
