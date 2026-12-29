//! The processes of the mail server. Each waits until it can work, works
//! under one configuration at a time, and goes on with the next one.
use super::{
    settings::{people, selected},
    Api, Backend, Configuration, Host, Issuance, Limits, Patience, Relay, Sending, SignIn, Step,
    Store, Unready, Unrecorded,
};
use crate::{
    acme::{
        self,
        challenge::{self, Current},
        http::{Https as AcmeHttps, ATTEMPT_DURATION},
    },
    admission::logical::Cell,
    application_log::Producer,
    clock::RuntimeClock,
    config::listener::Kind,
    https::{self, Https},
    https_api_storage::RequestMemory,
    https_upload,
    ids::{AccountId, BootId},
    machine::Machine,
    network_time,
    observability::{self, Kind as Event},
    ownership::SlotState,
    ports::{Clock, Deadline, Error},
    queue_clock::RetryFloor,
    smtp_receiving::{BoundListener, Control, Receiving},
    store_fs::{LockedRoot, PrivateRoot, RequestSpool, ResponseCoordinator},
    tls_admission::HandshakePool,
};
use std::{
    io::Write,
    net::TcpListener,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock,
    },
    thread,
    time::{Duration, Instant},
};
use td_alloc::{push_in, Alloc, Budget};
use td_crypto::{Entropy, SystemEntropy, TrustStore};
use td_mta_schema::write::Role;

/// How long one visit to the store may take.
const VISIT: Duration = Duration::from_secs(10);
/// How long to wait while something is missing, or for the next step
/// towards a certificate.
const WAIT: Duration = Duration::from_secs(5);
/// How often each process looks for something newer in the store.
pub const LOOK: Duration = Duration::from_secs(30);
/// How often to say what a service does, if that is what it did before.
const SIGN: Duration = Duration::from_secs(60);
/// How often to see whether the clock can still be used.
const CLOCK: Duration = Duration::from_secs(1);
/// How long an entry of the log may take.
const LOG: Duration = Duration::from_secs(2);

/// What a process has to say.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Said {
    Ready,
    Waiting(Unready),
    /// Nobody has accepted the terms of the certificate authority.
    Terms,
    Certified,
    CertificateFailed(acme::Error),
}

impl Said {
    /// Its name in the unit's log and in the store.
    pub fn state(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Waiting(Unready::Clock) => "waiting-for-time",
            Self::Waiting(Unready::Setup) => "waiting-for-setup",
            Self::Waiting(Unready::Certificate) => "waiting-for-certificate",
            Self::Waiting(Unready::Configuration | Unready::Trust) => "configuration-refused",
            Self::Waiting(Unready::Store(Error::Schema)) => "schema-changed",
            Self::Waiting(Unready::Store(_)) => "waiting-for-store",
            Self::Terms => "waiting-for-terms",
            Self::Certified => "certified",
            Self::CertificateFailed(_) => "certificate-failed",
        }
    }

    /// Whether what was `said` last may no longer hold after `step`, which
    /// does not say what does: an error is in no store, terms that were
    /// accepted are followed by work or by waiting, and after a failure there
    /// is work again.
    pub(super) fn over(said: Option<Self>, step: &Result<Step, acme::Error>) -> bool {
        match step {
            Err(_) => true,
            Ok(Step::Progress) => matches!(said, Some(Self::Terms | Self::CertificateFailed(_))),
            Ok(Step::Wait) => said == Some(Self::Terms),
            Ok(_) => false,
        }
    }
}

/// What the certificate's service said last, and whether it still has to say
/// how the certificate stands.
pub(super) struct Telling {
    pub(super) said: Option<Said>,
    pub(super) silent: bool,
}
impl Telling {
    pub(super) fn new() -> Self {
        Self {
            said: None,
            silent: true,
        }
    }

    pub(super) fn hear(&mut self, step: &Result<Step, acme::Error>) {
        self.silent |= Said::over(self.said, step);
    }

    /// What of `new` is news. An `error` leaves open how the certificate
    /// stands.
    pub(super) fn news(&mut self, new: Option<Said>, error: bool) -> Option<Said> {
        let news = new.filter(|new| self.said != Some(*new));
        self.silent = error || self.silent && news.is_none();
        self.said = new;
        news
    }
}

pub struct Process<'a> {
    pub store: Store<'a>,
    pub machine: &'a Machine,
    /// [`LOOK`], but for tests.
    pub look: Duration,
    /// Where the time service says what it heard.
    pub time: &'a Path,
    /// Stopped when the process is to end.
    pub stop: &'a Control,
    /// Hears what is new, once each time.
    pub say: &'a (dyn Fn(Said) + Sync),
}

/// What there is while one configuration is in use.
struct Under<'c> {
    configuration: &'c Configuration,
    clock: Arc<RuntimeClock>,
    control: Control,
}

/// Stops the other threads when one ends, however it ends.
struct Ending<'c>(&'c Control);
impl Drop for Ending<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// Where people come in, and what they are told while nobody can serve them.
struct Door<'c> {
    listener: &'c TcpListener,
    answer: &'c [u8],
}
impl Door<'_> {
    /// Send away whoever comes within `time`.
    fn refuse(&self, stop: &Control, time: Duration) {
        let began = Instant::now();
        if self.listener.set_nonblocking(true).is_err() {
            return stop.pause(time);
        }
        while !stop.stop_requested() && began.elapsed() < time {
            match self.listener.accept() {
                Ok((mut socket, _)) => {
                    // An empty send buffer takes it at once.
                    let _ = socket.set_nonblocking(true);
                    let _ = socket.write_all(self.answer);
                }
                Err(_) => stop.pause(Duration::from_millis(100)),
            }
        }
    }
}

/// Lets the log end when everything else has.
struct Last<'c>(&'c AtomicBool);
impl Drop for Last<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl Process<'_> {
    /// Keep in the store which of its states the service with this role is
    /// in, until it is over. The operator's `status` misses one that does
    /// not.
    pub fn sign(&self, role: Role, state: &Mutex<&'static str>, over: &AtomicBool) {
        let mut signed = "";
        let mut started = true;
        let mut next = Instant::now();
        while !over.load(Ordering::Acquire) {
            let state = state.lock().map_or("panicked", |state| *state);
            // A clock that is wrong writes nothing into the store.
            if (state != signed || Instant::now() >= next) && network_time::usable(self.time) {
                let end = Instant::now() + VISIT;
                let done = self.store.sign(role, state, started, end).is_ok();
                signed = if done { state } else { "" };
                started &= !done;
                next = Instant::now() + SIGN;
                if !done {
                    thread::park_timeout(WAIT);
                }
            }
            thread::park_timeout(Duration::from_millis(250));
        }
    }

    /// Receive messages from other servers.
    pub fn receive(&self, listener: &TcpListener) -> Result<(), Error> {
        let door = Some(Door {
            listener,
            answer: b"421 4.3.2 Not ready yet, try again later\r\n",
        });
        self.each(Role::Receive, door, |under| {
            let resolved = under.configuration.resolved();
            let policies = under.configuration.policies();
            let candidate = resolved.candidate();
            let plans = candidate.resources();
            let resources = plans.resources();
            let accounts = accounts(self.store.budget, under.configuration)?;
            let outbound = candidate.outbound().map_err(|_| Error::Corrupt)?;
            let mut resolvers = Vec::new();
            for index in 0..outbound.resolver_count() {
                let resolver = outbound.resolver(index).map_err(|_| Error::Corrupt)?;
                let endpoint = resolver.ok_or(Error::Corrupt)?.endpoint;
                push_in(self.store.budget, &mut resolvers, endpoint)
                    .map_err(|_| Error::Capacity)?;
            }
            let limits = resources.limits();
            let backend = Backend::new(
                under.configuration.service(self.store),
                &accounts,
                Limits {
                    message_bytes: limits.message_bytes,
                    header_bytes: limits.header_bytes,
                    recipients: limits.smtp_recipients,
                    work: *plans.admission().work(),
                },
                under.clock.clone(),
                policies.id().get(),
            )?;
            let allocation = Alloc::UNLIMITED;
            let handshakes = HandshakePool::new(limits.tls_handshakes)?;
            let served = candidate.with_graph(|records, text| {
                let rows = records.view(text).and_then(|view| view.listeners());
                let rows = rows.map_err(|_| Error::Corrupt)?;
                let mut row = None;
                for index in 0..rows.len() {
                    let known = rows.listener(index).map_err(|_| Error::Corrupt)?;
                    row = row.or(known.filter(|row| row.kind == Kind::DirectSmtp));
                }
                let row = row.ok_or(Error::Corrupt)?;
                let listener = BoundListener::new(listener.try_clone()?, row, policies)?;
                Receiving {
                    allocation: &allocation,
                    storage: &backend,
                    routes: records.routes(),
                    resources,
                    admission: plans.admission(),
                    timeouts: plans.timeouts(),
                    policies,
                    handshakes: &handshakes,
                    listeners: &[listener],
                    clock: under.clock.clone(),
                    rates: crate::smtp_rate::Policy::DEFAULT,
                }
                .run_with_resolvers(
                    &under.control,
                    || {
                        self.ready(under, observability::Listener::Smtp);
                        Ok(())
                    },
                    &resolvers,
                )
            });
            served.map_err(|_| Error::Corrupt)?
        })
    }

    /// Serve the accounts to td-mail. `scratch` is a directory of this
    /// process alone, for answers that a device fetches slowly.
    pub fn web(&self, listener: &TcpListener, scratch: &str) -> Result<(), Error> {
        let root = PrivateRoot::open(scratch).map_err(|_| Error::Invalid)?;
        let mut root = root.try_lock().map_err(|_| Error::Busy)?;
        let door = Some(Door {
            listener,
            answer: b"",
        });
        self.each(Role::Frontend, door, |under| {
            self.pages(listener, &mut root, under)
        })
    }

    fn pages(
        &self,
        listener: &TcpListener,
        root: &mut LockedRoot,
        under: &Under<'_>,
    ) -> Result<(), Error> {
        let budget = self.store.budget;
        let capacity = |_| Error::Capacity;
        let resolved = under.configuration.resolved();
        let policies = under.configuration.policies();
        let service = under.configuration.service(self.store);
        let route = under.configuration.route();
        let candidate = resolved.candidate();
        let plans = candidate.resources();
        let resources = plans.resources();
        let limits = resources.limits();
        let (clock, control) = (&under.clock, &under.control);
        let start = Deadline::after(clock.monotonic()?, 10_000)?;
        let mut states = [const { SlotState::EMPTY }; 4];
        let mut cells = [const { Cell::EMPTY }; 4];
        let responses = ResponseCoordinator::new(
            RequestSpool::open(root, clock.clone(), start)?,
            plans.admission(),
            &mut states,
            &mut cells,
            clock.clone(),
        )
        .map_err(|_| Error::Capacity)?;
        let memory = RequestMemory::new(resources)?;
        let people = people(budget, resolved)?;
        let served = candidate.with_graph(|records, text| {
            let view = records.view(text).map_err(|_| Error::Corrupt)?;
            let origins = view.origins().map_err(|_| Error::Corrupt)?;
            let rows = view.listeners().map_err(|_| Error::Corrupt)?;
            let mut row = None;
            for index in 0..rows.len() {
                let known = rows.listener(index).map_err(|_| Error::Corrupt)?;
                row = row.or(known.filter(|row| row.kind == Kind::Https));
            }
            let row = row.ok_or(Error::Corrupt)?;
            let listener = https::BoundListener::new(listener.try_clone()?, row, policies)?;

            let (mut users, mut sendings) = (Vec::new(), Vec::new());
            for person in &people {
                push_in(budget, &mut users, (person.username, person.id)).map_err(capacity)?;
                let sending = Sending {
                    catalog: &person.catalog,
                    identities: &person.addresses,
                    route: route.name(),
                };
                push_in(budget, &mut sendings, sending).map_err(capacity)?;
            }
            let mut apis = Vec::new();
            for (person, sending) in people.iter().zip(&sendings) {
                let api = Api {
                    service,
                    account: person.id,
                    responses: &responses,
                    resources,
                    memory: &memory,
                    session: &person.session,
                    sending: Some(sending),
                    response_maximum: plans.admission().disk().response_bytes,
                    admission: plans.admission(),
                    clock,
                    timeouts: plans.timeouts(),
                };
                push_in(budget, &mut apis, api).map_err(capacity)?;
            }
            let mut backends: Vec<&dyn https_upload::Backend> = Vec::new();
            for api in &apis {
                push_in(budget, &mut backends, api).map_err(capacity)?;
            }
            let sign_in = SignIn {
                service,
                accounts: &users,
                clock,
            };
            Https {
                listeners: &[listener],
                policies,
                handshakes: &HandshakePool::new(limits.tls_handshakes)?,
                authentication: &sign_in,
                origins: &origins,
                resources,
                timeouts: plans.timeouts(),
                clock: clock.clone(),
                backends: &backends,
                ready: &|| self.ready(under, observability::Listener::Jmap),
            }
            .run(control)
        });
        served.map_err(|_| Error::Corrupt)?
    }

    /// Hand to the smart host what the accounts want sent.
    pub fn relay(&self) -> Result<(), Error> {
        let mut boot = [0; 16];
        SystemEntropy::try_new()?.fill(&mut boot)?;
        let unrecorded = Unrecorded::default();
        self.each(Role::Relay, None, |under| {
            let configuration = under.configuration;
            let handshakes = HandshakePool::new(1)?;
            let mut host = Host::new(
                configuration.resolved(),
                configuration.policies(),
                &handshakes,
                under.clock.clone(),
                self.store.budget,
            )?;
            let network = || network_time::read(self.time);
            let stop = || self.stop.stop_requested();
            let mut relays = Vec::new();
            for account in accounts(self.store.budget, configuration)? {
                let relay = Relay {
                    service: configuration.service(self.store),
                    account,
                    route: configuration.route().name(),
                    boot: BootId::from_bytes(boot),
                    clock: under.clock.clone(),
                    network: &network,
                    stop: &stop,
                    retry: RetryFloor::DEFAULT,
                    patience: Patience::default(),
                    unrecorded: &unrecorded,
                };
                push_in(self.store.budget, &mut relays, relay).map_err(|_| Error::Capacity)?;
            }
            (self.say)(Said::Ready);
            Relay::run(&relays, &mut host, &under.control)
        })
    }

    /// Fill the search index.
    pub fn upkeep(&self) -> Result<(), Error> {
        let prepare = |until| selected(self.store, Role::Owner, self.machine, until);
        self.waiting(prepare, None, |service| {
            (self.say)(Said::Ready);
            let usable = || network_time::usable(self.time);
            service.upkeep(self.look, &usable, self.stop)
        })
    }

    /// Get the certificate and renew it, asked for on port 80 by its
    /// authority. `executable` is this program, which looks up addresses in
    /// a process of its own.
    pub fn certify(&self, listener: TcpListener, executable: &Path) -> Result<(), Error> {
        let mut boot = [0; 16];
        SystemEntropy::try_new()?.fill(&mut boot)?;
        let boot = BootId::from_bytes(boot);
        let trust = TrustStore::public_roots().map_err(|_| Error::Crypto)?;
        let mut names = Vec::new();
        for name in &self.machine.acme.names {
            let name = td_alloc::string_in(self.store.budget, name);
            push_in(
                self.store.budget,
                &mut names,
                name.map_err(|_| Error::Capacity)?,
            )
            .map_err(|_| Error::Capacity)?;
        }
        let current = RwLock::new(Current {
            names,
            token: String::new(),
            authorization: String::new(),
            expires: Instant::now(),
        });
        struct Answering<'c>(&'c challenge::Control);
        impl Drop for Answering<'_> {
            fn drop(&mut self) {
                self.0.stop();
            }
        }
        let answering = challenge::Control::default();
        thread::scope(|scope| {
            let end = Answering(&answering);
            let answers = scope.spawn(|| {
                let _end = Answering(&answering);
                challenge::run(listener, &current, &answering)
            });
            let work = Issuance {
                store: self.store,
                machine: self.machine,
                time: self.time,
                challenge: &current,
            };
            // The log is lost with the store, which the next step waits for.
            let note = |kind| {
                let _ = work.note(boot, kind);
            };
            let mut telling = Telling::new();
            while !self.stop.stop_requested() && !answering.stopped() {
                if !network_time::usable(self.time) {
                    let clock = Said::Waiting(Unready::Clock);
                    if let Some(clock) = telling.news(Some(clock), true) {
                        (self.say)(clock);
                    }
                    self.stop.pause(WAIT);
                    continue;
                }
                let mut authority = AcmeHttps {
                    executable,
                    directory: &self.machine.acme.directory,
                    trust: &trust,
                    deadline: Instant::now() + ATTEMPT_DURATION,
                };
                let step = work.step(&mut authority);
                // It could write nothing, and the next turn says why.
                if step.is_err() && !network_time::usable(self.time) {
                    continue;
                }
                telling.hear(&step);
                let error = step.is_err();
                let (new, pause) = match step {
                    Ok(Step::Terms) => (Some(Said::Terms), WAIT),
                    // Whoever starts it learns how it is, whatever is due,
                    // and so does who heard that it could not go on.
                    Ok(Step::Wait) if telling.silent => {
                        let stands = work.certified().ok().map(|certified| match certified {
                            true => Said::Certified,
                            false => Said::Waiting(Unready::Certificate),
                        });
                        (stands, WAIT)
                    }
                    Ok(Step::Wait) => (telling.said, WAIT),
                    Ok(Step::Rest) => (Some(Said::Ready), WAIT),
                    Ok(Step::Progress) => (None, Duration::ZERO),
                    Ok(Step::Certified(expires_utc_ms)) => {
                        note(Event::CertificateRenewed { expires_utc_ms });
                        (Some(Said::Certified), WAIT)
                    }
                    Ok(Step::Failed(error)) => {
                        note(Event::CertificateRenewalFailed { error });
                        (Some(Said::CertificateFailed(error)), WAIT)
                    }
                    Err(error) => {
                        let new = Said::CertificateFailed(error);
                        if telling.said != Some(new) {
                            note(Event::CertificateRenewalFailed { error });
                        }
                        (Some(new), WAIT)
                    }
                };
                if let Some(new) = telling.news(new, error) {
                    (self.say)(new);
                }
                self.stop.pause(pause);
            }
            drop(end);
            match answers.join() {
                Ok(Ok(())) => Ok(()),
                _ => Err(Error::WriterStopped),
            }
        })
    }

    fn ready(&self, under: &Under<'_>, protocol: observability::Listener) {
        under
            .control
            .log(Event::ListenerReady { protocol }, None, None);
        (self.say)(Said::Ready);
    }

    /// Prepare and work until told to stop. Work that ends as forbidden met
    /// another configuration than its own, or another store, and is prepared
    /// again.
    fn waiting<P>(
        &self,
        prepare: impl Fn(Instant) -> Result<P, Unready>,
        door: Option<Door<'_>>,
        mut work: impl FnMut(P) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut said = None;
        while !self.stop.stop_requested() {
            let prepared = if network_time::usable(self.time) {
                prepare(Instant::now() + VISIT)
            } else {
                Err(Unready::Clock)
            };
            match prepared {
                Ok(prepared) => {
                    said = None;
                    match work(prepared) {
                        Ok(()) | Err(Error::Forbidden) => {}
                        Err(error) => return Err(error),
                    }
                }
                Err(unready) => {
                    if said != Some(unready) {
                        (self.say)(Said::Waiting(unready));
                        said = Some(unready);
                    }
                    match &door {
                        Some(door) => door.refuse(self.stop, WAIT),
                        None => self.stop.pause(WAIT),
                    }
                }
            }
        }
        Ok(())
    }

    fn each(
        &self,
        role: Role,
        door: Option<Door<'_>>,
        mut work: impl FnMut(&Under<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let prepare = |until| Configuration::load(self.store, role, self.machine, until);
        self.waiting(prepare, door, |configuration| {
            let severity = configuration.resolved().candidate().minimum_severity();
            let clock = Arc::new(RuntimeClock::new());
            let service = configuration.service(self.store);
            let (producer, writer) =
                Producer::new(clock.clone(), service.selection.generation, severity)?;
            let under = Under {
                configuration: &configuration,
                clock,
                control: Control::with_logging(producer),
            };
            under.control.log(Event::ConfigActivated, None, None);
            let ended = AtomicBool::new(false);
            thread::scope(|scope| {
                let _last = Last(&ended);
                scope.spawn(|| {
                    let Some(producer) = under.control.logging() else {
                        return;
                    };
                    writer.run(producer, &ended, |events| {
                        if !network_time::usable(self.time) {
                            return Err(Error::Busy);
                        }
                        let end = Instant::now() + LOG;
                        self.store.log(role, service.epoch, events, end)
                    });
                });
                scope.spawn(|| self.watch(role, &under));
                let _ending = Ending(&under.control);
                let result = work(&under);
                let failed = !matches!(result, Ok(()) | Err(Error::Forbidden));
                under
                    .control
                    .log(Event::ServiceStopped { failed }, None, None);
                result
            })
        })
    }

    /// End the work when the process is told to stop, when the clock can no
    /// longer be used, or when the store has something newer.
    fn watch(&self, role: Role, under: &Under<'_>) {
        let _ending = Ending(&under.control);
        let (mut looked, mut timed) = (Instant::now(), Instant::now());
        while !under.control.stop_requested() && !self.stop.stop_requested() {
            if timed.elapsed() >= CLOCK {
                if !network_time::usable(self.time) {
                    return;
                }
                timed = Instant::now();
            }
            if looked.elapsed() >= self.look {
                let until = Instant::now() + VISIT;
                let configuration = under.configuration;
                // A store that does not answer has nothing newer to offer.
                if let Ok(true) = configuration.superseded(self.store, role, self.machine, until) {
                    return;
                }
                looked = Instant::now();
            }
            under.control.pause(Duration::from_millis(100));
        }
    }
}

fn accounts(budget: &Budget, configuration: &Configuration) -> Result<Vec<AccountId>, Error> {
    let identities = configuration.resolved().candidate().identities();
    let identities = identities.map_err(|_| Error::Corrupt)?;
    let mut accounts = Vec::new();
    for index in 0..identities.account_count() {
        let account = identities.account_at(index).map_err(|_| Error::Corrupt)?;
        push_in(budget, &mut accounts, account.ok_or(Error::Corrupt)?.id)
            .map_err(|_| Error::Capacity)?;
    }
    Ok(accounts)
}
