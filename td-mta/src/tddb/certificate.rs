//! The certificates the services show: agreeing to their authority's terms,
//! and getting and renewing them. ACME.md, "One attempt", says what an
//! attempt may write and what it reports.
use super::{
    owner::{Failure, Owner},
    publish::{refusal, until, upload, Content, Stop, SETTLE},
    service::{at_epoch, capacity, client_error, epoch, uint, Store},
    RoleSocket,
};
use crate::{
    acme::{
        self,
        challenge::Current,
        http::Exchange,
        order::{self, Persistence, Settings, State},
    },
    ids::{BootId, StoreEpoch},
    machine::{Asked, Machine},
    network_time,
    observability::{Context, Event, Kind},
    ports::Error,
};
use std::{
    path::Path,
    sync::{PoisonError, RwLock},
    time::{Duration, Instant},
};
use td_alloc::{push_in, string_in, Budget};
use td_crypto::SystemEntropy;
use td_db_client::wire::{Arg, CallIn};
use td_db_types::Value;
use td_mta_schema::{
    snapshot::{self, singleton},
    write::{Failure as Refused, Role, Writer},
};

/// Who works on certificates. There is one such process, since only one can
/// have port 80; its successor goes on at once where it ended.
const WORKER: &[u8; 16] = b"td-mta-acme-unit";
/// How long one visit to the store may take.
const VISIT: Duration = Duration::from_secs(10);
/// How long an answer for the authority stays available after a step.
const ANSWER: Duration = Duration::from_secs(150);

/// How the certificate is doing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Certificate {
    /// How many there have been: 0 while the first is still to come.
    pub generation: u64,
    pub expires_ms: i64,
    /// The attempts that failed since one succeeded, and when the next is.
    pub failures: u32,
    pub next_ms: i64,
}

/// What one attempt did. How the certificate stands is not in it: that is
/// worked out from what the store holds, by [`Issuance::stored`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Step {
    /// Nobody has agreed to the authority's terms yet.
    Terms,
    /// Nothing, or what there was to do before a later time.
    Wait,
    /// The next step can follow at once.
    Progress,
    /// There is a new certificate, which expires then.
    Certified(i64),
    /// The failure and when the next attempt is are in the store.
    Failed(acme::Error),
}

struct Known {
    revision: u64,
    state: State,
    generation: u64,
}
impl Known {
    fn certificate(&self) -> Certificate {
        Certificate {
            generation: self.generation,
            expires_ms: self.state.expires_ms,
            failures: self.state.failures,
            next_ms: self.state.next_ms,
        }
    }
}

fn known(
    db: &mut Writer<'_, RoleSocket>,
    certificate: &str,
) -> Result<Option<Known>, snapshot::Error> {
    let args = [Arg::Value(Value::Text(certificate))];
    singleton(db, "acme_profile", &args, |row| {
        let Some(Value::Bytes(state)) = row.get(5) else {
            return Err(snapshot::Error::Integrity);
        };
        Ok(Known {
            revision: uint(row, 2)?,
            state: State::decode(state).map_err(|_| snapshot::Error::Integrity)?,
            generation: uint(row, 6)?,
        })
    })
}

/// The slots of the certificates in the store, by their names.
fn slots(
    db: &mut Writer<'_, RoleSocket>,
    budget: &Budget,
) -> Result<Vec<(u32, String)>, snapshot::Error> {
    let mut slots = Vec::new();
    snapshot::known(db, "acme_slots", &[], (16, 1), |row| {
        let slot = u32::try_from(uint(row, 0)?).ok().filter(|slot| *slot < 16);
        let (Some(slot), Some(Value::Text(name))) = (slot, row.get(1)) else {
            return Err(snapshot::Error::Integrity);
        };
        let name = string_in(budget, name).map_err(capacity)?;
        push_in(budget, &mut slots, (slot, name)).map_err(capacity)
    })?;
    Ok(slots)
}

/// The state of a certificate that is still to be asked for.
pub(super) struct Claim<'c> {
    certificate: &'c str,
    settings: [u8; 32],
    initial: Vec<u8>,
    slot: u32,
}
impl Claim<'_> {
    pub(super) fn args<'v>(&'v self, epoch: Value<'v>) -> [Arg<'v>; 7] {
        [
            Value::Text(self.certificate),
            Value::Bytes(&self.settings),
            Value::Bytes(WORKER),
            Value::Bytes(&self.initial),
            Value::Uint(u64::from(self.slot)),
            Value::Null,
            epoch,
        ]
        .map(Arg::Value)
    }
}

impl Owner<'_> {
    /// Agree to the terms of the machine's certificate authority, which is
    /// asked for nothing before. The configuration is selected again so that
    /// the services may read the certificate. Those before it go.
    pub fn accept_terms(&mut self, machine: &Machine) -> Result<(), Failure> {
        let selected = self.selected()?;
        self.publish(&selected, &selected.text, machine, None, &[], true)
    }

    /// The states that are missing for the certificate of the server itself
    /// and for the `policies`, once no others are kept. None while nobody has
    /// agreed to the terms, if nobody `accepts` them now either.
    pub(super) fn claims<'c>(
        &mut self,
        machine: &'c Machine,
        policies: &'c [Asked],
        accepts: bool,
    ) -> Result<Option<Vec<Claim<'c>>>, Failure> {
        let budget = self.store.budget;
        let all = || {
            let own = (machine.certificate.as_str(), &machine.acme);
            let policies = policies.iter();
            std::iter::once(own).chain(policies.map(|one| (one.certificate.as_str(), &one.acme)))
        };
        // The authority knows the server by one account, also after the
        // server's name changed, which only the policies then have.
        let (slots, mut account) = self.read(|db| {
            let mut account = None;
            for (name, _) in all() {
                account = match known(db, name) {
                    // One that cannot be read is no reason to change nothing else.
                    Err(snapshot::Error::Integrity) => None,
                    own => own?.map(|own| own.state),
                };
                if account.is_some() {
                    break;
                }
            }
            Ok((slots(db, budget)?, account))
        })?;
        let slot = |name: &str| slots.iter().find(|(_, own)| own == name).map(|own| own.0);
        if slot(&machine.certificate).is_none() && !accepts {
            return Ok(None);
        }
        let mut used = all()
            .filter_map(|(name, _)| slot(name))
            .fold(0u32, |used, slot| used | 1 << slot);
        let mut claims = Vec::new();
        for (certificate, acme) in all().filter(|(name, _)| slot(name).is_none()) {
            let mut state = State::initial().map_err(|_| Error::Crypto)?;
            let own = |text: &str| string_in(budget, text).map_err(|_| Error::Capacity);
            if certificate != machine.certificate {
                state.name = own(acme.names.first().ok_or(Error::Invalid)?)?;
            }
            if let Some(account) = &account {
                state.account_key = own(&account.account_key)?;
                state.account = own(&account.account)?;
            }
            let slot = used.trailing_ones();
            if slot >= 16 {
                return Err(Error::Capacity.into());
            }
            used |= 1 << slot;
            let claim = Claim {
                certificate,
                settings: acme.identity().map_err(|_| Error::Invalid)?,
                initial: state.encode(),
                slot,
            };
            push_in(budget, &mut claims, claim).map_err(|_| Error::Capacity)?;
            account.get_or_insert(state);
        }
        Ok(Some(claims))
    }

    /// How the certificate of this name stands. None if nobody agreed to the
    /// terms for it.
    pub fn certificate(&mut self, name: &str) -> Result<Option<Certificate>, Error> {
        let known = self.read(|db| known(db, name))?;
        Ok(known.map(|known| known.certificate()))
    }
}

/// The process that has port 80, at work on one certificate.
#[derive(Clone, Copy)]
pub struct Issuance<'a> {
    pub store: Store<'a>,
    /// The certificate's name in the store, and what it is asked for.
    pub certificate: &'a str,
    pub acme: &'a Settings,
    /// Where the time service says what it heard. The authority may answer
    /// slowly, so each write looks at it.
    pub time: &'a Path,
    /// What the authority finds on port 80 when it asks, for each
    /// certificate that is being asked for.
    pub challenge: &'a RwLock<Vec<Current>>,
    /// What tells this process from every other in the log.
    pub boot: BootId,
}

impl<'a> Issuance<'a> {
    /// What the store holds. None before the terms are agreed to.
    fn look(&self) -> Result<Option<Found>, Error> {
        let end = Instant::now() + VISIT;
        let mut entropy = SystemEntropy::try_new()?;
        let mut db = self.store.connect(Role::Acme, end, &mut entropy)?;
        let Some(epoch) = epoch(&mut db)? else {
            return Ok(None);
        };
        let Some(known) = at_epoch(&mut db, epoch, |db| known(db, self.certificate))? else {
            return Ok(None);
        };
        let now = db.now().map_err(client_error)?;
        Ok(Some(Found { epoch, known, now }))
    }

    /// The certificate as the store holds it, and the store's time. None
    /// before the terms are agreed to.
    pub fn stored(&self) -> Result<Option<(Certificate, i64)>, Error> {
        let found = self.look()?;
        Ok(found.map(|found| (found.known.certificate(), found.now)))
    }

    /// Take the right to change what was found.
    fn claim(&self, found: &Found) -> Result<Held<'_, 'a>, Error> {
        let settings = self.acme.identity().map_err(|_| Error::Invalid)?;
        let mut held = Held {
            work: self,
            epoch: found.epoch,
            revision: found.known.revision,
            certified: false,
        };
        let args = [
            Value::Text(self.certificate),
            Value::Bytes(&settings),
            Value::Bytes(WORKER),
            Value::Bytes(b""),
            Value::Null,
            Value::Uint(held.revision),
        ];
        held.write("acme_claim", &args, None)?;
        Ok(held)
    }

    /// Say in the log of the store of an attempt what became of it. Nothing
    /// depends on that, so it may fail.
    fn note(&self, epoch: StoreEpoch, step: Step) -> Result<(), Error> {
        let kind = match step {
            Step::Certified(expires_utc_ms) => Kind::CertificateRenewed { expires_utc_ms },
            Step::Failed(error) => Kind::CertificateRenewalFailed { error },
            Step::Terms | Step::Wait | Step::Progress => return Ok(()),
        };
        if !network_time::usable(self.time) {
            return Err(Error::Busy);
        }
        let end = Instant::now() + VISIT;
        let context = Context {
            boot: self.boot,
            utc_ms: Some(network_time::machine()),
            config_generation: 0,
            connection: None,
            request: None,
            transaction: None,
            submission: None,
        };
        let event = Event { context, kind };
        self.store.log(Role::Acme, epoch, &[event], end).map(|_| ())
    }

    /// Take one step towards a certificate, or a new one, if one is due. An
    /// error says that the store did not take what became of it: it is due
    /// again.
    pub fn step(&self, exchange: &mut impl Exchange) -> Result<Step, Error> {
        let (epoch, step) = self.quiet(exchange)?;
        if let Some(epoch) = epoch {
            let _ = self.note(epoch, step);
        }
        Ok(step)
    }

    /// The same without a word in the store's log, which names no host.
    fn quiet(&self, exchange: &mut impl Exchange) -> Result<(Option<StoreEpoch>, Step), Error> {
        let result = self.look().and_then(|found| {
            let Some(found) = found else {
                return Ok((None, Step::Terms));
            };
            let epoch = found.epoch;
            Ok((Some(epoch), self.attempt(found, exchange)?))
        });
        if result.is_err() {
            let all = self.challenge.write();
            let mut all = all.unwrap_or_else(PoisonError::into_inner);
            if let Some(own) = all.iter_mut().find(|one| one.names == self.acme.names) {
                own.expires = Instant::now();
            }
        }
        result
    }

    /// Take a step for the policy of a domain, if one is due: they take turns
    /// by their places in the store, of which `last` had the one before. The
    /// server's own certificate has nothing to do with it, whatever happens
    /// to theirs.
    pub fn policy(
        &self,
        last: &mut Option<u32>,
        exchange: &mut impl Exchange,
    ) -> Result<Step, Error> {
        let all = self.policies()?;
        let own = |one: &Current| {
            let mut policies = all.iter().map(|policy| &policy.asked.acme.names);
            one.names == self.acme.names || policies.any(|names| *names == one.names)
        };
        self.challenge
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(own);
        let mut due: Option<(u32, bool, Issuance<'_>)> = None;
        for policy in &all {
            let work = Issuance {
                certificate: &policy.asked.certificate,
                acme: &policy.asked.acme,
                ..*self
            };
            // The authority may still ask for what is not due.
            if let Some(answer) = &policy.answer {
                let [token, authorization] = answer;
                work.answer(work.answers(token, authorization)?);
            }
            // The first after the last one, or else the first.
            let after = last.is_none_or(|last| policy.slot > last);
            if policy.due && due.as_ref().is_none_or(|due| after && !due.1) {
                due = Some((policy.slot, after, work));
            }
        }
        let Some((slot, _, work)) = due else {
            return Ok(Step::Wait);
        };
        *last = Some(slot);
        work.quiet(exchange).map(|(_, step)| step)
    }

    /// The certificates in the store that are asked for as this machine asks,
    /// each for the host that its state names. A state that cannot be read
    /// is nobody else's trouble.
    fn policies(&self) -> Result<Vec<Policy>, Error> {
        let budget = self.store.budget;
        let end = Instant::now() + VISIT;
        let mut entropy = SystemEntropy::try_new()?;
        let mut db = self.store.connect(Role::Acme, end, &mut entropy)?;
        let Some(epoch) = epoch(&mut db)? else {
            return Ok(Vec::new());
        };
        let found = at_epoch(&mut db, epoch, |db| {
            let mut found = Vec::new();
            for (slot, name) in slots(db, budget)? {
                if name == self.certificate {
                    continue;
                }
                let known = match known(db, &name) {
                    Err(snapshot::Error::Integrity) => None,
                    known => known?,
                };
                if let Some(known) = known.filter(|known| !known.state.name.is_empty()) {
                    push_in(budget, &mut found, (slot, name, known.state)).map_err(capacity)?;
                }
            }
            Ok(found)
        })?;
        let now = db.now().map_err(client_error)?;
        let mut policies = Vec::new();
        for (slot, name, state) in found {
            let asked = match Asked::new(budget, self.acme, &state.name) {
                Err(Error::Invalid) => continue,
                asked => asked?,
            };
            if asked.certificate != name {
                continue;
            }
            let own = |text: &str| string_in(budget, text).map_err(|_| Error::Capacity);
            let policy = Policy {
                slot,
                asked,
                due: now >= state.next_ms,
                answer: match state.token.is_empty() {
                    true => None,
                    false => Some([own(&state.token)?, own(&state.key_authorization)?]),
                },
            };
            push_in(budget, &mut policies, policy).map_err(|_| Error::Capacity)?;
        }
        Ok(policies)
    }

    fn attempt(&self, found: Found, exchange: &mut impl Exchange) -> Result<Step, Error> {
        let state = &found.known.state;
        self.answer(self.answers(&state.token, &state.key_authorization)?);
        let now = found.now;
        if now < found.known.state.next_ms {
            return Ok(Step::Wait);
        }
        let mut held = self.claim(&found)?;
        let mut state = found.known.state;
        let Err(error) = order::advance(self.acme, &mut state, exchange, &mut held, now) else {
            return Ok(match held.certified {
                true => Step::Certified(state.expires_ms),
                false if state.next_ms <= now => Step::Progress,
                false => Step::Wait,
            });
        };
        self.failed(found.epoch, found.known.generation, error)
    }

    /// Note that the attempt to follow certificate `last` of the store
    /// `epoch` ended in `error`.
    fn failed(&self, epoch: StoreEpoch, last: u64, error: acme::Error) -> Result<Step, Error> {
        // The store may have taken what it did not answer. What it holds
        // counts, never what this process meant to write. Another store
        // knows nothing of this attempt.
        let again = self.look()?.filter(|again| again.epoch == epoch);
        let again = again.ok_or(Error::Conflict)?;
        if again.known.generation > last {
            return Ok(Step::Certified(again.known.state.expires_ms));
        }
        let mut held = self.claim(&again)?;
        let mut state = again.known.state;
        state.failed(again.now);
        if let acme::Error::RetryAt(at) = error {
            state.next_ms = state.next_ms.max(at);
        }
        held.keep(&state, None)?;
        Ok(Step::Failed(error))
    }

    /// What the authority is to find for a token. There is a place for it
    /// from then on.
    fn answers(&self, token: &str, authorization: &str) -> Result<[String; 2], Error> {
        let budget = self.store.budget;
        let own = |text: &str| string_in(budget, text).map_err(|_| Error::Capacity);
        let answers = [own(token)?, own(authorization)?];
        let mut all = self
            .challenge
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if !all.iter().any(|one| one.names == self.acme.names) {
            let mut names = Vec::new();
            for name in &self.acme.names {
                push_in(budget, &mut names, own(name)?).map_err(|_| Error::Capacity)?;
            }
            let place = Current {
                names,
                token: String::new(),
                authorization: String::new(),
                expires: Instant::now(),
            };
            push_in(budget, &mut *all, place).map_err(|_| Error::Capacity)?;
        }
        Ok(answers)
    }

    /// Answer the authority with these.
    fn answer(&self, [token, authorization]: [String; 2]) {
        let all = self.challenge.write();
        let mut all = all.unwrap_or_else(PoisonError::into_inner);
        if let Some(own) = all.iter_mut().find(|one| one.names == self.acme.names) {
            own.token = token;
            own.authorization = authorization;
            own.expires = Instant::now() + ANSWER;
        }
    }
}

/// The certificate for the host of a policy, as the worker finds it.
struct Policy {
    slot: u32,
    asked: Asked,
    due: bool,
    /// The token of an order under way, and what the authority wants to see.
    answer: Option<[String; 2]>,
}

/// What a step starts from.
struct Found {
    epoch: StoreEpoch,
    known: Known,
    /// The time in the store.
    now: i64,
}

/// The right to change what the store holds, until somebody else takes it.
struct Held<'w, 'a> {
    work: &'w Issuance<'a>,
    epoch: StoreEpoch,
    revision: u64,
    certified: bool,
}

impl Held<'_, '_> {
    /// Make one transaction of one call with `args`, a chain of certificates
    /// and its key if there is a `pair`, and the epoch of the store they are
    /// for. Under a clock that is wrong nothing is written.
    fn write(
        &mut self,
        name: &str,
        args: &[Value<'_>],
        pair: Option<(&[u8], &[u8])>,
    ) -> Result<(), Error> {
        if !network_time::usable(self.work.time) {
            return Err(Error::Busy);
        }
        let end = Instant::now() + VISIT;
        let mut entropy = SystemEntropy::try_new()?;
        let mut db = self.work.store.connect(Role::Acme, end, &mut entropy)?;
        let mut all = [Arg::Value(Value::Null); 7];
        let mut slots = all.iter_mut();
        // The arguments first: zip takes from its left side before it stops.
        for (arg, slot) in args.iter().zip(slots.by_ref()) {
            *slot = Arg::Value(*arg);
        }
        let mut count = args.len();
        let handle;
        if let Some((chain, key)) = pair {
            let own = Content::of(chain)?;
            handle = upload(&mut db, (chain, &own.digest), end, |_| Ok(()))?;
            for (slot, arg) in slots.zip([Value::Blob(&handle), Value::Bytes(key)]) {
                *slot = Arg::Value(arg);
            }
            count += 2;
        }
        let epoch = all.get_mut(count).ok_or(Error::Capacity)?;
        *epoch = Arg::Value(Value::Bytes(self.epoch.as_bytes()));
        count += 1;
        let statement = db.statement(name).ok_or(Error::Corrupt)?;
        let args = all.get(..count).ok_or(Error::Capacity)?;
        match db.publish(&[CallIn { statement, args }], until(end), |_, _| ()) {
            Ok(()) => {}
            Err(Refused::Unknown { pending, .. }) => {
                let store = &self.work.store;
                match store.settle(&pending, Instant::now() + SETTLE, &mut entropy) {
                    Ok(()) => {}
                    Err(Stop::Refused(error)) => return Err(error),
                    Err(Stop::Again | Stop::Unknown) => return Err(Error::Busy),
                }
            }
            Err(refused) => return Err(refusal(refused)),
        }
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    fn keep(&mut self, state: &State, certificate: Option<(&[u8], &[u8])>) -> Result<(), Error> {
        let bytes = state.encode();
        let args = [
            Value::Text(self.work.certificate),
            Value::Bytes(WORKER),
            Value::Uint(self.revision),
            Value::Bytes(&bytes),
        ];
        let name = match certificate {
            Some(_) => "acme_publish",
            None => "acme_save",
        };
        // What can fail comes before the change.
        let answers = self.work.answers(&state.token, &state.key_authorization)?;
        self.write(name, &args, certificate)?;
        self.certified |= certificate.is_some();
        self.work.answer(answers);
        Ok(())
    }
}

impl Persistence for Held<'_, '_> {
    fn save(
        &mut self,
        state: &State,
        certificate: Option<(&[u8], &[u8])>,
    ) -> Result<(), acme::Error> {
        self.keep(state, certificate).map_err(|error| match error {
            Error::Capacity => acme::Error::Capacity,
            Error::Crypto | Error::Entropy => acme::Error::Crypto,
            Error::Deadline => acme::Error::Deadline,
            Error::Conflict => acme::Error::Conflict,
            _ => acme::Error::Database,
        })
    }
}
