//! The selected configuration, loaded for one of the services.
use super::{
    service::{at_epoch, capacity, epoch, selection, uint, Quotas, Selection, Service, Store},
    view::read_body,
    RoleSocket,
};
use crate::{
    account_configuration,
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
    ids::{MaterialVersion, StoreEpoch},
    machine::Machine,
    ports::Error,
    route::Route,
    tls_policy::{MaterialKind, TlsPolicies},
};
use std::{
    io::{self, Read},
    sync::Arc,
    time::Instant,
};
use td_alloc::{format_into, Budget, Buffer};
use td_crypto::{ClockHandle, SystemEntropy};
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
    /// The store cannot be used now.
    Store(Error),
    /// There is no smart host or no account yet.
    Setup,
    /// There is no valid certificate.
    Certificate,
    /// The configuration cannot be used. Operator commands select none such.
    Configuration,
}
impl From<Error> for Unready {
    fn from(error: Error) -> Self {
        Self::Store(error)
    }
}

/// Bytes that are overwritten when they are no longer needed.
struct Secret {
    bytes: Buffer<u8>,
    read: usize,
}
impl Secret {
    fn new(bytes: Buffer<u8>) -> Self {
        Self { bytes, read: 0 }
    }
    fn copy(budget: &Budget, bytes: &[u8]) -> Result<Self, Error> {
        let mut own = Buffer::filled(budget, bytes.len(), 0).map_err(|_| Error::Capacity)?;
        own.copy_from_slice(bytes);
        Ok(Self::new(own))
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

/// The certificate the store holds for the services, and its key.
struct Certificate {
    generation: u64,
    settings: [u8; 32],
    chain: Buffer<u8>,
    key: Secret,
}

/// A configuration as one service uses it.
pub struct Configuration {
    epoch: StoreEpoch,
    selection: Selection,
    quotas: Quotas,
    route: Route,
    resolved: ResolvedProfile,
    policies: GenerationLease<TlsPolicies>,
    /// The number of the certificate in use, for a service that shows one.
    certificate: Option<u64>,
}

/// The selected configuration as every service begins to read it.
fn begun<'a>(
    store: Store<'a>,
    db: &mut Writer<'_, RoleSocket>,
    machine: &Machine,
) -> Result<(Service<'a>, Loaded), Unready> {
    let epoch = epoch(db)?.ok_or(Unready::Setup)?;
    let found = at_epoch(db, epoch, |db| {
        let Some(selection) = selection(db)? else {
            return Ok(None);
        };
        let text = text(db, store.budget, &selection.version)?;
        Ok(Some((selection, text)))
    })?;
    let (selection, text) = found.ok_or(Unready::Setup)?;
    let has = account_configuration::has(&text).map_err(|_| Unready::Configuration)?;
    if !(has.smart_host && has.account) {
        return Err(Unready::Setup);
    }
    let loaded = parse(store.budget, &text, machine).map_err(|_| Unready::Configuration)?;
    let service = Service {
        store,
        epoch,
        selection,
        quotas: Quotas::of(loaded.candidate().resources().admission()),
    };
    Ok((service, loaded))
}

/// Serve the selected configuration without a secret or a certificate.
pub(super) fn selected<'a>(
    store: Store<'a>,
    role: Role,
    machine: &Machine,
    until: Instant,
) -> Result<Service<'a>, Unready> {
    let mut entropy = SystemEntropy::try_new().map_err(Error::from)?;
    let mut db = store.connect(role, until, &mut entropy)?;
    begun(store, &mut db, machine).map(|(service, _)| service)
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
        let (service, loaded) = begun(store, &mut db, machine)?;
        let relay = loaded.candidate().outbound();
        let relay = relay.ok().and_then(|outbound| outbound.relay().ok());
        let relay = relay.ok_or(Unready::Configuration)?;
        let route = Route::from_relay(store.budget, "smart-host", relay)
            .map_err(|_| Unready::Configuration)?;
        let mut scratch =
            Buffer::filled(store.budget, stream::SCRATCH_BYTES, 0).map_err(|_| Error::Capacity)?;
        let mut failed = None;
        let resolved =
            materialize::read_service_text(loaded.serving(roles), &mut scratch, |reference| {
                let kind = match reference.target() {
                    Target::RelayPassword => Kind::Password,
                    _ => return Err(Error::Invalid),
                };
                service.secret(&mut db, reference.path(), kind)
            })
            .map_err(|failure| match failure.error() {
                materialize::Error::Input(error) => Unready::Store(*error),
                _ => Unready::Configuration,
            })?;
        let mut own = None;
        if !roles.relay() {
            let found = service.certificate(&mut db, &machine.certificate)?;
            own = Some(found.ok_or(Unready::Certificate)?);
        }
        let certificate = own.as_ref().map(|own| own.generation);
        let clock = TlsClockSource::new(Arc::new(RuntimeClock::new()));
        let mut domain = GenerationSet::at_startup();
        let policies = TlsPolicies::prepare_service(
            domain.reserve()?,
            &resolved,
            Arc::new(ClockHandle::new(clock)),
            |request| {
                let secret = match (request.kind(), own.as_mut()) {
                    (MaterialKind::RelayCa, _) => {
                        let path = request.path().ok_or(Error::Invalid)?;
                        service.secret(&mut db, path, Kind::Authority)
                    }
                    (_, Some(own)) if request.managed_settings() != Some(own.settings) => {
                        Err(Error::Tls)
                    }
                    (MaterialKind::Chain, Some(own)) => Secret::copy(store.budget, &own.chain),
                    (MaterialKind::Key, Some(own)) => Secret::copy(store.budget, &own.key.bytes),
                    _ => Err(Error::Invalid),
                };
                secret.inspect_err(|error| failed = Some(*error))
            },
        )
        .map_err(|_| match failed {
            Some(Error::Tls) | None if !roles.relay() => Unready::Certificate,
            Some(error) => Unready::Store(error),
            None => Unready::Configuration,
        })?;
        // Nothing was published before.
        drop(
            domain
                .publish(policies)
                .map_err(|refused| Unready::Store(refused.error()))?,
        );
        let policies = domain.current().ok_or(Error::Corrupt)?;
        Ok(Self {
            epoch: service.epoch,
            selection: service.selection,
            quotas: service.quotas,
            route,
            resolved,
            policies,
            certificate,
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
    pub fn superseded(
        &self,
        store: Store<'_>,
        role: Role,
        machine: &Machine,
        until: Instant,
    ) -> Result<bool, Error> {
        let mut entropy = SystemEntropy::try_new()?;
        let mut db = store.connect(role, until, &mut entropy)?;
        at_epoch(&mut db, self.epoch, |db| {
            if selection(db)? != Some(self.selection) {
                return Ok(true);
            }
            let mut newest = None;
            if self.certificate.is_some() {
                snapshot::rows(db, "service_certificate_generations", &[], |row| {
                    if row.get(0) == Some(Value::Text(&machine.certificate)) {
                        newest = Some(uint(row, 1)?);
                    }
                    Ok(())
                })?;
            }
            Ok(newest != self.certificate)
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

/// Read a configuration's text together with what the machine adds to it.
#[allow(clippy::result_large_err)]
pub(super) fn parse(
    budget: &Budget,
    text: &[u8],
    machine: &Machine,
) -> Result<Loaded, BuildError<stream::Error<dispatch::Error>>> {
    let capacity = || BuildError::Input(stream::Error::Capacity);
    let storage = Storage::try_new().map_err(|_| capacity())?;
    let scratch = Buffer::filled(budget, stream::SCRATCH_BYTES, 0);
    let mut scratch = scratch.map_err(|_| capacity())?;
    let accounts = account_configuration::accounts(text).map_err(|_| capacity())?;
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

/// A secret of the given kind, if the caller may have it.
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
            return Err(snapshot::Error::Integrity);
        }
        Ok((uint(row, 1)?, digest(row, 2)?, blob(row, 3)?))
    })?;
    row.map(|row| checked(db, budget, row, kind.most()))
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
