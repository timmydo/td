//! Bounded reuse for fully consumed, counted HTTP exchanges: agents, each a
//! transport client keeping one idle HTTP/1.1 connection, leased one
//! exchange at a time, and the HTTP/2 connections counted HTTPS requests
//! share (`crate::transport::h2::Pool`).
use super::{Method, Policy, Request, WORKERS};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const IDLE: Duration = Duration::from_secs(4);
const LIFETIME: Duration = Duration::from_secs(60);
const REQUESTS: usize = 16;

pub(super) fn can_reuse(request: &Request) -> bool {
    (request.unix_socket.is_some() || super::https(&request.url, request.browser))
        && !request.public
        && !request.stream
        && match request.method {
            Method::Get => request.redirects == Some(0),
            Method::Post => !request.body.is_empty(),
            _ => false,
        }
}

#[derive(PartialEq, Eq)]
struct Key {
    browser: bool,
    unix_socket: Option<td_fs::SocketPath>,
    roots: Option<Vec<u8>>,
    redirects: u32,
    loopback: bool,
    budget: Duration,
}
impl Key {
    fn for_request(request: &Request, policy: Policy, budget: Duration) -> Option<Self> {
        // A public request keeps no HTTP/1.1 connection: it judges its
        // addresses against this machine's networks afresh. Over HTTP/2 it
        // may share a pooled connection, but only with public requests to
        // the same origin under the same share key (`super::h2_share`), on
        // a connection at most 60 s old, relying on the judgment made when
        // that connection opened: TLS binds it to the origin it
        // authenticated, its peer address is fixed, and nothing is looked
        // up again, so no rebinding reaches it. Streams retain their
        // process-owned idle deadlines. The transport resends nothing on a
        // kept HTTP/1.1 connection; an empty POST, possibly a complete
        // mutation, stays off one regardless.
        if !can_reuse(request) {
            return None;
        }
        Some(Self {
            browser: request.browser,
            unix_socket: request.unix_socket,
            roots: request.tls_ca.clone(),
            redirects: match request.method {
                Method::Get => request.redirects.unwrap_or(super::MAX_REDIRECTS),
                _ => 0,
            },
            loopback: policy.loopback_for(request.public),
            budget,
        })
    }
}

/// A transport client, its address policy and its kept connection
/// (`super::build_agent`).
pub(super) struct Agent {
    pub client: crate::transport::Client,
}

struct Cached {
    key: Key,
    agent: Agent,
    born: Instant,
    idle: Instant,
    requests: usize,
}
impl Cached {
    fn reusable(&self, now: Instant) -> bool {
        self.requests < REQUESTS
            && now
                .checked_duration_since(self.born)
                .is_some_and(|age| age < LIFETIME)
            && now
                .checked_duration_since(self.idle)
                .is_some_and(|age| age < IDLE)
    }
}

#[derive(Default)]
pub(super) struct Pool {
    idle: Mutex<Vec<Cached>>,
    /// The service's HTTP/2 connections, which counted HTTPS requests share
    /// (`super::build_agent`).
    pub h2: std::sync::Arc<crate::transport::h2::Pool>,
}

/// Exclusively owns an agent until its response has been completely consumed.
/// Drop discards it; only an explicitly successful exchange may return it.
pub(super) struct Lease {
    agent: Agent,
    reuse: Option<(Key, Instant, usize)>,
}
impl Lease {
    pub fn agent(&self) -> &Agent {
        &self.agent
    }
}
impl Pool {
    pub fn acquire(
        &self,
        request: &Request,
        policy: Policy,
        budget: Duration,
        now: Instant,
        build: impl FnOnce() -> Result<Agent, super::Fault>,
    ) -> Result<Lease, super::Fault> {
        let key = Key::for_request(request, policy, budget);
        if let Some(key) = key.as_ref() {
            if let Ok(mut entries) = self.idle.lock() {
                entries.retain(|entry| entry.reusable(now));
                if let Some(index) = entries.iter().rposition(|entry| entry.key == *key) {
                    // Each exchange's deadline starts with its call, so a
                    // reused agent starts afresh.
                    let entry = entries.swap_remove(index);
                    return Ok(Lease {
                        agent: entry.agent,
                        reuse: Some((entry.key, entry.born, entry.requests)),
                    });
                }
            }
        }
        let agent = build()?;
        Ok(Lease {
            agent,
            reuse: key.map(|key| (key, now, 0)),
        })
    }

    pub fn completed(&self, lease: Lease, now: Instant) {
        let Some((key, born, requests)) = lease.reuse else {
            return;
        };
        let entry = Cached {
            key,
            agent: lease.agent,
            born,
            idle: now,
            requests: requests.saturating_add(1),
        };
        if !entry.reusable(now) {
            return;
        }
        if let Ok(mut entries) = self.idle.lock() {
            entries.retain(|entry| entry.reusable(now));
            if entries.len() >= WORKERS {
                entries.remove(0);
            }
            entries.push(entry);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::cell::Cell;
    const POLICY: Policy = Policy {
        allow_loopback: true,
        allow_private_loopback: false,
    };
    fn request() -> Request {
        Request {
            browser: false,
            unix_socket: None,
            tls_ca: None,
            method: Method::Get,
            url: "https://localhost/".into(),
            headers: Vec::new(),
            limit: 10,
            redirects: Some(0),
            stream: false,
            public: false,
            deadline: None,
            body: Vec::new(),
            bulk: false,
            navigation: false,
            rest: 0,
        }
    }
    fn acquire(pool: &Pool, request: &Request, now: Instant, builds: &Cell<usize>) -> Lease {
        pool.acquire(request, POLICY, Duration::from_secs(60), now, || {
            builds.set(builds.get() + 1);
            Ok(Agent {
                client: crate::transport::Client::new(
                    crate::transport::public_tls().unwrap(),
                    Duration::from_secs(1),
                ),
            })
        })
        .unwrap()
    }
    #[test]
    fn exclusive_checkout_successful_return_and_trust_separation() {
        let pool = Pool::default();
        let builds = Cell::new(0);
        let now = Instant::now();
        let request = request();
        let first = acquire(&pool, &request, now, &builds);
        let concurrent = acquire(&pool, &request, now, &builds);
        assert_eq!(builds.get(), 2);
        drop(concurrent); // An incomplete response must not return an agent.
        pool.completed(first, now);
        let reused = acquire(&pool, &request, now, &builds);
        assert_eq!(builds.get(), 2);
        pool.completed(reused, now);
        let ordinary = Key::for_request(&request, POLICY, Duration::from_secs(60));
        let mut changed = request;
        changed.browser = true;
        assert!(ordinary != Key::for_request(&changed, POLICY, Duration::from_secs(60)));
        changed.browser = false;
        changed.tls_ca = Some(b"distinct-root-policy".to_vec());
        let different = acquire(&pool, &changed, now, &builds);
        assert_eq!(builds.get(), 3);
        drop(different);
        let again = acquire(&pool, &changed, now, &builds);
        assert_eq!(builds.get(), 4);
        drop(again);
    }
    #[test]
    fn retirement_uses_injected_time_and_request_counts() {
        let pool = Pool::default();
        let builds = Cell::new(0);
        let now = Instant::now();
        let request = request();
        for _ in 0..16 {
            let lease = acquire(&pool, &request, now, &builds);
            assert_eq!(builds.get(), 1);
            pool.completed(lease, now);
        }
        let lease = acquire(&pool, &request, now, &builds);
        assert_eq!(builds.get(), 2);
        pool.completed(lease, now);
        let lease = acquire(&pool, &request, now + Duration::from_secs(4), &builds);
        assert_eq!(builds.get(), 3);
        // Artificially model a long exchange completing near the lifetime cap.
        pool.completed(lease, now + Duration::from_secs(63));
        let lease = acquire(&pool, &request, now + Duration::from_secs(64), &builds);
        assert_eq!(builds.get(), 4);
        drop(lease);
    }
}
