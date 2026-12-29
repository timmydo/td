//! The certificate the services show: agreeing to its authority's terms,
//! and getting and renewing it. ACME.md, "One attempt", says what an attempt
//! may write and what it reports.
use super::{
    owner::{Failure, Owner},
    publish::{refusal, until, upload, Content, Stop, SETTLE},
    service::{at_epoch, client_error, epoch, uint, Store},
    RoleSocket,
};
use crate::{
    acme::{
        self,
        challenge::Current,
        http::Exchange,
        order::{self, Persistence, State},
    },
    ids::{BootId, StoreEpoch},
    machine::Machine,
    network_time,
    observability::{Context, Event, Kind},
    ports::Error,
};
use std::{
    path::Path,
    sync::{PoisonError, RwLock},
    time::{Duration, Instant},
};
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
    machine: &Machine,
) -> Result<Option<Known>, snapshot::Error> {
    let args = [Arg::Value(Value::Text(&machine.certificate))];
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

impl Owner<'_> {
    /// Agree to the terms of the machine's certificate authority, which is
    /// asked for nothing before. The configuration is selected again so that
    /// the services may read the certificate. Of those before it only the one
    /// they show now stays.
    pub fn accept_terms(&mut self, machine: &Machine) -> Result<(), Failure> {
        let epoch = self.epoch;
        let epoch = Value::Bytes(epoch.as_bytes());
        let own = [Value::Text(&machine.certificate), epoch].map(Arg::Value);
        self.change(&[("acme_forget", &own)])?;
        let (known, used) = self.read(|db| {
            let mut used = 0u16;
            snapshot::known(db, "acme_slots", &[], (16, 1), |row| {
                let slot = u32::try_from(uint(row, 0)?).ok();
                let slot = slot.and_then(|slot| 1u16.checked_shl(slot));
                used |= slot.ok_or(snapshot::Error::Integrity)?;
                Ok(())
            })?;
            Ok((known(db, machine)?.is_some(), used))
        })?;
        if !known {
            if used == u16::MAX {
                return Err(Error::Capacity.into());
            }
            let settings = machine.acme.identity().map_err(|_| Error::Invalid)?;
            let initial = State::initial().map_err(|_| Error::Crypto)?.encode();
            self.change(&[(
                "acme_claim",
                &[
                    Value::Text(&machine.certificate),
                    Value::Bytes(&settings),
                    Value::Bytes(WORKER),
                    Value::Bytes(&initial),
                    Value::Uint(u64::from(used.trailing_ones())),
                    Value::Null,
                    epoch,
                ]
                .map(Arg::Value),
            )])?;
        }
        let selected = self.selected()?;
        self.select(&selected, &selected.text, machine)
    }

    /// None if nobody agreed to the terms.
    pub fn certificate(&mut self, machine: &Machine) -> Result<Option<Certificate>, Error> {
        let known = self.read(|db| known(db, machine))?;
        Ok(known.map(|known| known.certificate()))
    }
}

/// The process that has port 80.
pub struct Issuance<'a> {
    pub store: Store<'a>,
    pub machine: &'a Machine,
    /// Where the time service says what it heard. The authority may answer
    /// slowly, so each write looks at it.
    pub time: &'a Path,
    /// What the authority finds on port 80 when it asks.
    pub challenge: &'a RwLock<Current>,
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
        let Some(known) = at_epoch(&mut db, epoch, |db| known(db, self.machine))? else {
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
        let settings = self.machine.acme.identity().map_err(|_| Error::Invalid)?;
        let mut held = Held {
            work: self,
            epoch: found.epoch,
            revision: found.known.revision,
            certified: false,
        };
        let args = [
            Value::Text(&self.machine.certificate),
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
        let result = self.look().and_then(|found| {
            let Some(found) = found else {
                return Ok(Step::Terms);
            };
            let epoch = found.epoch;
            let step = self.attempt(found, exchange)?;
            let _ = self.note(epoch, step);
            Ok(step)
        });
        if result.is_err() {
            if let Ok(mut current) = self.challenge.write() {
                current.expires = Instant::now();
            }
        }
        result
    }

    fn attempt(&self, found: Found, exchange: &mut impl Exchange) -> Result<Step, Error> {
        self.answer(self.answers(&found.known.state)?);
        let now = found.now;
        if now < found.known.state.next_ms {
            return Ok(Step::Wait);
        }
        let mut held = self.claim(&found)?;
        let mut state = found.known.state;
        let settings = &self.machine.acme;
        let Err(error) = order::advance(settings, &mut state, exchange, &mut held, now) else {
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

    /// The token and the answer to it that `state` holds.
    fn answers(&self, state: &State) -> Result<[String; 2], Error> {
        let own =
            |text: &str| td_alloc::string_in(self.store.budget, text).map_err(|_| Error::Capacity);
        Ok([own(&state.token)?, own(&state.key_authorization)?])
    }

    /// Answer the authority with these.
    fn answer(&self, [token, authorization]: [String; 2]) {
        let current = self.challenge.write();
        let mut current = current.unwrap_or_else(PoisonError::into_inner);
        current.token = token;
        current.authorization = authorization;
        current.expires = Instant::now() + ANSWER;
    }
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
            Value::Text(&self.work.machine.certificate),
            Value::Bytes(WORKER),
            Value::Uint(self.revision),
            Value::Bytes(&bytes),
        ];
        let name = match certificate {
            Some(_) => "acme_publish",
            None => "acme_save",
        };
        // What can fail comes before the change.
        let answers = self.work.answers(state)?;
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
