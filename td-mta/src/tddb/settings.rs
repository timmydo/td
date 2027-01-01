//! The selected configuration, loaded for one of the services.
use super::{
    owner::complete,
    service::{at_epoch, capacity, epoch, selection, uint, Quotas, Selection, Service, Store},
    view::read_body,
    RoleSocket,
};
use crate::{
    account_configuration as edits,
    clock::{RuntimeClock, TlsClockSource},
    config::{
        dispatch,
        inputs::Target,
        load::{self, Loaded},
        materialize::{self, ResolvedProfile},
        profile::Roles,
        stanza::Pending,
        storage::{BuildError, Storage},
        stream,
        syntax::MAX_INPUT_BYTES,
    },
    generations::{GenerationLease, GenerationSet},
    identity_catalog::Catalog,
    ids::{AccountId, IdentityId, MaterialVersion, StoreEpoch},
    jmap_session::{Concurrency, Session},
    machine::{Asked, Machine},
    ports::{Clock, Error},
    route::Route,
    tls_policy::{MaterialKind, TlsPolicies},
};
use std::{
    io::{self, Read},
    sync::Arc,
    time::Instant,
};
use td_alloc::{format_into, push_in, string_in, Budget, Buffer};
use td_crypto::{ClockHandle, Provider, ServerIdentity, SystemEntropy};
use td_db_client::wire::{Arg, Row};
use td_db_types::Value;
use td_mta_schema::{
    snapshot::{self, singleton},
    write::{Role, Writer},
};

/// How a text names something secret, before its id. The parser takes it for
/// a path; none is ever opened.
pub(super) const SECRET: &str = "/secret/";
/// The most a chain of certificates may take.
const MAX_CHAIN: usize = 65_536;

/// What a secret is, as the store numbers it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(super) enum Kind {
    Password = 1,
    Authority = 4,
}
impl Kind {
    pub(super) fn most(self) -> usize {
        match self {
            Self::Password => 1026,
            Self::Authority => 131_072,
        }
    }
}

/// Why a service cannot do its work yet. Each ends without a restart.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Unready {
    /// The machine does not know the time yet.
    Clock,
    /// The store cannot be used now.
    Store(Error),
    /// There is no account yet, or no smart host for the relay.
    Setup,
    /// There is no valid certificate.
    Certificate,
    /// The configuration cannot be used. Operator commands select none such.
    Configuration,
    /// Nor can the authorities a smart host is checked against.
    Trust,
}
impl From<Error> for Unready {
    fn from(error: Error) -> Self {
        Self::Store(error)
    }
}

/// Bytes that are overwritten when they are no longer needed.
pub(super) struct Secret {
    bytes: Buffer<u8>,
    read: usize,
}
impl Secret {
    pub(super) fn new(bytes: Buffer<u8>) -> Self {
        Self { bytes, read: 0 }
    }
    pub(super) fn copy(budget: &Budget, bytes: &[u8]) -> Result<Self, Error> {
        let mut own = Buffer::filled(budget, bytes.len(), 0).map_err(|_| Error::Capacity)?;
        own.copy_from_slice(bytes);
        Ok(Self::new(own))
    }
    pub(super) fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub(super) fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.bytes
    }
}
impl Drop for Secret {
    fn drop(&mut self) {
        self.bytes.fill(0);
        std::hint::black_box(&mut self.bytes);
    }
}
impl Read for Secret {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let mut rest = self.bytes.get(self.read..).unwrap_or_default();
        let count = rest.read(out)?;
        self.read += count;
        Ok(count)
    }
}

/// A certificate the store holds for the services, and its key.
pub(super) struct Certificate {
    generation: u64,
    settings: [u8; 32],
    chain: Buffer<u8>,
    key: Secret,
}
impl Certificate {
    /// Whether clients take it for the host that it was `asked` for.
    fn serves(&self, asked: &Asked, now: u64) -> bool {
        let names = asked.acme.names.first().map(String::as_str);
        asked.acme.identity() == Ok(self.settings)
            && ServerIdentity::from_pem(&self.chain, &self.key.bytes, names.as_slice(), Some(now))
                .is_ok()
    }
}

/// A configuration as one service uses it.
pub struct Configuration {
    epoch: StoreEpoch,
    selection: Selection,
    quotas: Quotas,
    route: Route,
    resolved: ResolvedProfile,
    policies: GenerationLease<TlsPolicies>,
    /// The certificates that the store had for the service, with the number
    /// of each: also one that it cannot show.
    certificates: Vec<(String, u64)>,
}

/// The certificates that a service shows, and those that the store has.
#[derive(Default)]
struct Shown {
    own: Vec<Certificate>,
    found: Vec<(String, u64)>,
}
impl Shown {
    /// Note a certificate that the store has, whether it is of use or not.
    fn note(&mut self, budget: &Budget, name: String, own: &Certificate) -> Result<(), Error> {
        push_in(budget, &mut self.found, (name, own.generation)).map_err(|_| Error::Capacity)
    }

    fn show(&mut self, budget: &Budget, own: Certificate) -> Result<(), Error> {
        push_in(budget, &mut self.own, own).map_err(|_| Error::Capacity)
    }
}

/// The selected configuration as every service begins to read it. The one
/// that serves the policies of the domains leaves those out for which there
/// is no certificate, and looks for them again when there is another. The
/// others have nothing to do with policies. Only the relay needs a smart
/// host: the others serve without one, and what is sent waits in the queue.
fn begun<'a>(
    store: Store<'a>,
    db: &mut Writer<'_, RoleSocket>,
    machine: &Machine,
    roles: Roles,
) -> Result<(Service<'a>, Loaded, Shown), Unready> {
    let epoch = epoch(db)?.ok_or(Unready::Setup)?;
    let found = at_epoch(db, epoch, |db| {
        let Some(selection) = selection(db)? else {
            return Ok(None);
        };
        let text = text(db, store.budget, &selection.version)?;
        Ok(Some((selection, text)))
    })?;
    let (selection, text) = found.ok_or(Unready::Setup)?;
    let has = edits::has(&text).map_err(|_| Unready::Configuration)?;
    if !has.account || (roles.relay() && !has.smart_host) {
        return Err(Unready::Setup);
    }
    let text = complete(store.budget, &text).map_err(|_| Error::Capacity)?;
    let mut service = Service {
        store,
        epoch,
        selection,
        quotas: Quotas::default(),
    };
    let budget = store.budget;
    let mut shown = Shown::default();
    let mut served = Vec::new();
    if roles.jmap() {
        let now = RuntimeClock::new().sample()?.utc_ms.max(0).unsigned_abs() / 1000;
        for asked in asked(budget, &text, machine).map_err(|error| match error {
            edits::Error::Capacity => Unready::Store(Error::Capacity),
            _ => Unready::Configuration,
        })? {
            let Some(own) = service.certificate(db, &asked.certificate)? else {
                continue;
            };
            let serves = own.serves(&asked, now);
            let name = string_in(budget, &asked.certificate).map_err(|_| Error::Capacity)?;
            shown.note(budget, name, &own)?;
            if serves {
                shown.show(budget, own)?;
                push_in(budget, &mut served, asked.certificate).map_err(|_| Error::Capacity)?;
            }
        }
    }
    let loaded = parse_with(budget, &text, machine, &mut |domain| {
        let asked = policy(budget, machine, domain)?;
        Ok(Some(asked.certificate).filter(|name| served.contains(name)))
    })
    .map_err(|_| Unready::Configuration)?;
    service.quotas = Quotas::of(loaded.candidate().resources().admission());
    Ok((service, loaded, shown))
}

fn policy(budget: &Budget, machine: &Machine, domain: &str) -> Result<Asked, edits::Error> {
    machine.policy(budget, domain).map_err(|error| match error {
        Error::Capacity => edits::Error::Capacity,
        _ => edits::Error::Invalid,
    })
}

/// The certificates that the policies in `text` need.
pub(super) fn asked(
    budget: &Budget,
    text: &[u8],
    machine: &Machine,
) -> Result<Vec<Asked>, edits::Error> {
    let mut all = Vec::new();
    edits::mta_sts(text, |domain, _| {
        let asked = policy(budget, machine, domain)?;
        push_in(budget, &mut all, asked).map_err(|_| edits::Error::Capacity)
    })?;
    Ok(all)
}

/// Serve under the selected configuration without reading it.
pub(super) fn selected<'a>(
    store: Store<'a>,
    role: Role,
    until: Instant,
) -> Result<Service<'a>, Unready> {
    let mut entropy = SystemEntropy::try_new().map_err(Error::from)?;
    let mut db = store.connect(role, until, &mut entropy)?;
    let epoch = epoch(&mut db)?.ok_or(Unready::Setup)?;
    let selection = at_epoch(&mut db, epoch, selection)?.ok_or(Unready::Setup)?;
    Ok(Service {
        store,
        epoch,
        selection,
        quotas: Quotas::default(),
    })
}

/// What a service makes of a configuration, with the secrets that `secret`
/// finds and the certificates `own` if it shows any. [`Owner::select`]
/// refuses what this does.
pub(super) fn prepare(
    budget: &Budget,
    loaded: Loaded,
    roles: Roles,
    own: &[Certificate],
    secret: &mut dyn FnMut(&str, Kind) -> Result<Secret, Error>,
) -> Result<(ResolvedProfile, GenerationLease<TlsPolicies>), Unready> {
    let mut scratch =
        Buffer::filled(budget, stream::SCRATCH_BYTES, 0).map_err(|_| Error::Capacity)?;
    let mut failed = None;
    let resolved =
        materialize::read_service_text(loaded.serving(roles), &mut scratch, |reference| {
            match reference.target() {
                Target::RelayPassword => secret(reference.path(), Kind::Password),
                _ => Err(Error::Invalid),
            }
        })
        .map_err(|failure| match failure.error() {
            materialize::Error::Input(error) => lacking(*error),
            _ => Unready::Configuration,
        })?;
    let clock = TlsClockSource::new(Arc::new(RuntimeClock::new()));
    let mut domain = GenerationSet::at_startup();
    let policies = TlsPolicies::prepare_service(
        domain.reserve()?,
        &resolved,
        Arc::new(ClockHandle::new(clock)),
        |request| {
            let settings = request.managed_settings();
            let shown = own.iter().find(|own| Some(own.settings) == settings);
            let found = match (request.kind(), shown) {
                (MaterialKind::RelayCa, _) => {
                    let path = request.path().ok_or(Error::Invalid)?;
                    secret(path, Kind::Authority)
                }
                (MaterialKind::Chain, Some(own)) => Secret::copy(budget, &own.chain),
                (MaterialKind::Key, Some(own)) => Secret::copy(budget, &own.key.bytes),
                (_, None) if !own.is_empty() => Err(Error::Tls),
                _ => Err(Error::Invalid),
            };
            found.inspect_err(|error| failed = Some(*error))
        },
    )
    .map_err(|_| match failed {
        Some(Error::Tls) | None if !roles.relay() => Unready::Certificate,
        Some(error) => lacking(error),
        None => Unready::Trust,
    })?;
    // Nothing was published before.
    drop(
        domain
            .publish(policies)
            .map_err(|refused| Unready::Store(refused.error()))?,
    );
    let policies = domain.current().ok_or(Error::Corrupt)?;
    Ok((resolved, policies))
}

/// Why there is no service without something the store did not give.
fn lacking(error: Error) -> Unready {
    match error {
        // It names what the store does not have.
        Error::Invalid | Error::NotFound => Unready::Configuration,
        error => Unready::Store(error),
    }
}

/// An account as td-mail is shown it.
pub(super) struct Person<'c> {
    pub(super) id: AccountId,
    pub(super) username: &'c str,
    pub(super) session: Session,
    pub(super) catalog: Catalog,
    pub(super) addresses: Vec<(IdentityId, &'c str)>,
}

/// Everybody whom a configuration names. [`Owner::select`] refuses what
/// this does.
pub(super) fn people<'c>(
    budget: &Budget,
    configuration: &'c ResolvedProfile,
) -> Result<Vec<Person<'c>>, Error> {
    let capacity = |_| Error::Capacity;
    let candidate = configuration.candidate();
    let resources = candidate.resources().resources();
    let identities = candidate.identities().map_err(|_| Error::Corrupt)?;
    let concurrency = Concurrency {
        uploads: 1,
        requests: resources.https_body_workers(),
    };
    let found = candidate.with_graph(|records, text| {
        let origins = records.view(text).and_then(|view| view.origins());
        let origins = origins.map_err(|_| Error::Corrupt)?;
        let origin = origins.iter().copied().next().ok_or(Error::Corrupt)?;
        let mut people = Vec::new();
        for index in 0..identities.account_count() {
            let account = identities.account_at(index).map_err(|_| Error::Corrupt)?;
            let account = account.ok_or(Error::Corrupt)?;
            let (id, username) = (account.id, account.username);
            let session = Session::mail_submission(origin, account, resources, concurrency)?;
            let text = configuration.resolved_text();
            let catalog =
                Catalog::prepare_for_account(text, id, &Provider).map_err(|_| Error::Invalid)?;
            let mut addresses = Vec::new();
            for index in 0..identities.len() {
                let identity = identities.identity(index).map_err(|_| Error::Corrupt)?;
                let identity = identity.ok_or(Error::Corrupt)?;
                if identity.account == id {
                    let address = (identity.id, identity.email);
                    push_in(budget, &mut addresses, address).map_err(capacity)?;
                }
            }
            let person = Person {
                id,
                username,
                session,
                catalog,
                addresses,
            };
            push_in(budget, &mut people, person).map_err(capacity)?;
        }
        Ok(people)
    });
    found.map_err(|_| Error::Corrupt)?
}

impl Configuration {
    /// Load what `role` needs, by `until`.
    pub fn load(
        store: Store<'_>,
        role: Role,
        machine: &Machine,
        until: Instant,
    ) -> Result<Self, Unready> {
        let roles = match role {
            Role::Frontend => Roles::JMAP,
            Role::Receive => Roles::RECEIVE,
            Role::Relay => Roles::RELAY,
            _ => return Err(Error::Invalid.into()),
        };
        let roles = Roles::from_bits(roles).ok_or(Error::Invalid)?;
        let mut entropy = SystemEntropy::try_new().map_err(Error::from)?;
        let mut db = store.connect(role, until, &mut entropy)?;
        let (service, loaded, mut shown) = begun(store, &mut db, machine, roles)?;
        let relay = loaded.candidate().outbound();
        let relay = relay.ok().and_then(|outbound| outbound.relay().ok());
        let relay = relay.ok_or(Unready::Configuration)?;
        let route = Route::from_relay(store.budget, "smart-host", relay)
            .map_err(|_| Unready::Configuration)?;
        if !roles.relay() {
            let found = service.certificate(&mut db, &machine.certificate)?;
            let own = found.ok_or(Unready::Certificate)?;
            let name = string_in(store.budget, &machine.certificate);
            shown.note(store.budget, name.map_err(|_| Error::Capacity)?, &own)?;
            shown.show(store.budget, own)?;
        }
        let (resolved, policies) = prepare(
            store.budget,
            loaded,
            roles,
            &shown.own,
            &mut |path, kind| service.secret(&mut db, path, kind),
        )?;
        Ok(Self {
            epoch: service.epoch,
            selection: service.selection,
            quotas: service.quotas,
            route,
            resolved,
            policies,
            certificates: shown.found,
        })
    }

    pub fn service<'a>(&self, store: Store<'a>) -> Service<'a> {
        Service {
            store,
            epoch: self.epoch,
            selection: self.selection,
            quotas: self.quotas,
        }
    }
    pub fn resolved(&self) -> &ResolvedProfile {
        &self.resolved
    }
    pub fn policies(&self) -> &GenerationLease<TlsPolicies> {
        &self.policies
    }
    pub fn route(&self) -> &Route {
        &self.route
    }

    /// Whether the store has another configuration or certificate by now.
    pub fn superseded(&self, store: Store<'_>, role: Role, until: Instant) -> Result<bool, Error> {
        let mut entropy = SystemEntropy::try_new()?;
        let mut db = store.connect(role, until, &mut entropy)?;
        if self.service(store).superseded(&mut db)? {
            return Ok(true);
        }
        if self.certificates.is_empty() {
            return Ok(false);
        }
        at_epoch(&mut db, self.epoch, |db| {
            let (mut same, mut other) = (0usize, false);
            snapshot::rows(db, "service_certificate_generations", &[], |row| {
                let (name, generation) = (row.get(0), uint(row, 1)?);
                let known = self
                    .certificates
                    .iter()
                    .any(|(own, shown)| name == Some(Value::Text(own)) && *shown == generation);
                same += usize::from(known);
                other |= !known;
                Ok(())
            })?;
            Ok(other || same != self.certificates.len())
        })
    }
}

impl Service<'_> {
    fn secret(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        path: &str,
        kind: Kind,
    ) -> Result<Secret, Error> {
        let version = path.strip_prefix(SECRET).ok_or(Error::Invalid)?;
        let version = MaterialVersion::parse(version).map_err(|_| Error::Invalid)?;
        self.read(db, |db| {
            secret(db, self.budget, "service_material", version, kind)
        })?
        .ok_or(Error::NotFound)
        .map(Secret::new)
    }

    fn certificate(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        name: &str,
    ) -> Result<Option<Certificate>, Error> {
        self.read(db, |db| {
            let args = [Arg::Value(Value::Text(name))];
            let row = singleton(db, "service_certificate", &args, |row| {
                let Some(Value::Bytes(key)) = row.get(2) else {
                    return Err(snapshot::Error::Integrity);
                };
                let key = Secret::copy(self.budget, key).map_err(capacity)?;
                Ok((uint(row, 0)?, blob(row, 1)?, key, digest(row, 3)?))
            })?;
            let Some((generation, chain, key, settings)) = row else {
                return Ok(None);
            };
            Ok(Some(Certificate {
                generation,
                settings,
                chain: whole(db, self.budget, &chain, MAX_CHAIN)?,
                key,
            }))
        })
    }
}

impl Quotas {
    pub(super) fn of(plan: &crate::admission::Plan) -> Self {
        Self {
            body_bytes: plan.disk().body_bytes,
            blob_count: plan.disk().blob_count,
            upload_bytes: plan.upload_bytes(),
            queue_bytes: plan.queue_bytes(),
            queue_submissions: plan.queue_submissions(),
        }
    }
}

/// Read a configuration's text together with what the machine adds to it, for
/// a purpose that no domain's policy matters to.
#[allow(clippy::result_large_err)]
pub(super) fn parse(
    budget: &Budget,
    text: &[u8],
    machine: &Machine,
) -> Result<Loaded, BuildError<stream::Error<dispatch::Error>>> {
    parse_with(budget, text, machine, &mut |_| Ok(None))
}

/// As [`parse`], with the policies of the domains for which `certificate`
/// names one.
#[allow(clippy::result_large_err)]
pub(super) fn parse_with(
    budget: &Budget,
    text: &[u8],
    machine: &Machine,
    certificate: &mut dyn FnMut(&str) -> Result<Option<String>, edits::Error>,
) -> Result<Loaded, BuildError<stream::Error<dispatch::Error>>> {
    let capacity = || BuildError::Input(stream::Error::Capacity);
    let served = match edits::with_mta_sts(text, |domain, _| certificate(domain)) {
        Err(edits::Error::Capacity) => return Err(capacity()),
        served => served.ok(),
    };
    let text = served.as_deref().unwrap_or(text);
    let storage = Storage::try_new().map_err(|_| capacity())?;
    let scratch = Buffer::filled(budget, stream::SCRATCH_BYTES, 0);
    let mut scratch = scratch.map_err(|_| capacity())?;
    // What this cannot read, the parser refuses with the reason.
    let accounts = edits::accounts(text).unwrap_or_default();
    let mut line = [0; 64];
    let postmaster = match accounts.first() {
        Some(first) => format_into(
            &mut line,
            format_args!("postmaster_account = \"{first}\"\n"),
        ),
        None => Ok(""),
    }
    .map_err(|_| capacity())?;
    let mut whole = text
        .chain(&b"\n"[..])
        .chain(machine.text().as_bytes())
        .chain(postmaster.as_bytes());
    load::read(storage, &mut Pending::new(), &mut scratch, &mut whole)
        .map_err(|failed| failed.into_parts().1)
}

/// The text of a stored configuration.
pub(super) fn text(
    db: &mut Writer<'_, RoleSocket>,
    budget: &Budget,
    version: &[u8; 16],
) -> Result<Buffer<u8>, snapshot::Error> {
    let args = [Arg::Value(Value::Bytes(version))];
    let row = singleton(db, "config_version", &args, |row| {
        Ok((uint(row, 0)?, digest(row, 1)?, blob(row, 2)?))
    })?;
    let row = row.ok_or(snapshot::Error::Integrity)?;
    checked(db, budget, row, MAX_INPUT_BYTES)
}

/// A secret, if the store has one of the given kind that the caller may have.
pub(super) fn secret(
    db: &mut Writer<'_, RoleSocket>,
    budget: &Budget,
    statement: &'static str,
    version: MaterialVersion,
    kind: Kind,
) -> Result<Option<Buffer<u8>>, snapshot::Error> {
    let args = [Arg::Value(Value::Bytes(version.as_bytes()))];
    let row = singleton(db, statement, &args, |row| {
        if uint(row, 0)? != u64::from(kind as u8) {
            return Ok(None);
        }
        Ok(Some((uint(row, 1)?, digest(row, 2)?, blob(row, 3)?)))
    })?;
    row.flatten()
        .map(|row| checked(db, budget, row, kind.most()))
        .transpose()
}

/// Stored bytes of a known length and digest.
fn checked(
    db: &mut Writer<'_, RoleSocket>,
    budget: &Budget,
    (length, digest, handle): (u64, [u8; 32], [u8; 32]),
    most: usize,
) -> Result<Buffer<u8>, snapshot::Error> {
    let length = usize::try_from(length)
        .ok()
        .filter(|length| *length <= most);
    let length = length.ok_or(snapshot::Error::Integrity)?;
    let mut bytes = Buffer::filled(budget, length, 0).map_err(capacity)?;
    read_body(db, &handle, &digest, &mut bytes)?;
    Ok(bytes)
}

/// Stored bytes whose length only their end tells.
fn whole(
    db: &mut Writer<'_, RoleSocket>,
    budget: &Budget,
    handle: &[u8; 32],
    most: usize,
) -> Result<Buffer<u8>, snapshot::Error> {
    let mut bytes = Buffer::filled(budget, most + 1, 0).map_err(capacity)?;
    let mut used = 0;
    while let Some(rest) = bytes.get_mut(used..).filter(|rest| !rest.is_empty()) {
        let count = db.blob_read(handle, used as u64, rest);
        let count = count.map_err(snapshot::Error::Client)?;
        if count == 0 {
            break;
        }
        used += count;
    }
    if used == 0 || used > most {
        return Err(snapshot::Error::Integrity);
    }
    let mut own = Buffer::filled(budget, used, 0).map_err(capacity)?;
    own.copy_from_slice(bytes.get(..used).ok_or(snapshot::Error::Integrity)?);
    Ok(own)
}

fn digest(row: Row<'_>, column: usize) -> Result<[u8; 32], snapshot::Error> {
    match row.get(column) {
        Some(Value::Bytes(bytes)) => bytes.try_into().map_err(|_| snapshot::Error::Integrity),
        _ => Err(snapshot::Error::Integrity),
    }
}

fn blob(row: Row<'_>, column: usize) -> Result<[u8; 32], snapshot::Error> {
    match row.get(column) {
        Some(Value::Blob(handle)) => Ok(*handle),
        _ => Err(snapshot::Error::Integrity),
    }
}
