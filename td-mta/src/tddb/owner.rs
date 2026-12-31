//! What operator commands do in the store. Each change is one transaction,
//! and a command that is interrupted between two of them leaves a store that
//! works and in which it can be repeated.
use super::{
    publish::{refusal, until, upload, Content, Stop},
    service::{at_epoch, epoch, id, selection, Store},
    settings::{asked, parse_with, people, prepare, secret, text, Kind, Secret, Unready, SECRET},
    view::successor,
    RoleSocket,
};
use crate::{
    account_configuration::{self as edits, has},
    config::{material, materialize::ResolvedProfile, profile::Roles, storage::BuildError},
    device_credentials::operation::{prepare_creation, Creation},
    format::row::INITIAL_INBOX,
    ids::{AccountId, DeviceId, MaterialVersion, StoreEpoch},
    machine::Machine,
    mta_sts::{self, Policy},
    ports::Error,
};
use std::time::Instant;
use td_alloc::{format_in, Budget, Buffer};
use td_crypto::{Entropy, SystemEntropy, TrustStore};
use td_db_client::wire::{AbortReason, Arg, CallIn};
use td_db_types::Value;
use td_mta_schema::{
    abort,
    snapshot::{self, singleton, Extent},
    write::{Failure as Refused, Role, Writer},
};

/// What a configuration that names nothing yet consists of.
const EMPTY: &[u8] = b"version = 1\n";
/// What stands for the smart host, and for the first account, while the
/// rest of a configuration is checked before there is one.
const NO_HOST: &str = "\n[relay]\nhost = \"smart-host.invalid\"\nport = 465\n\
username = \"none\"\npassword_file = \"/none\"\n";
const NO_ACCOUNT: &str = "\n[account \"00000000000000000000000000000000\"]\nusername = \"none\"\n\
[domain \"none.invalid\"]\n[alias \"none@none.invalid\"]\n\
account = \"00000000000000000000000000000000\"\n\
[identity \"00000000000000000000000000000000\"]\n\
account = \"00000000000000000000000000000000\"\nemail = \"none@none.invalid\"\n";

/// How many domains can announce a policy. The store has room for sixteen
/// certificates, and one is the server's own.
pub const MAX_POLICIES: usize = 15;

/// How long a device is shown after it was revoked. Its row goes with the
/// next one made after that.
const DEVICE_MS: i64 = 30 * 86_400_000;

/// The text of the selected configuration, and its number in this store: 0
/// if none is.
pub struct Selected {
    pub text: Buffer<u8>,
    pub(super) generation: u64,
    /// A store that took this one's place counts for itself.
    epoch: StoreEpoch,
}
impl Selected {
    /// Whether nothing was selected between the two, in the same store.
    pub fn is(&self, other: &Self) -> bool {
        (self.epoch, self.generation) == (other.epoch, other.generation)
    }
}

#[derive(Debug)]
pub enum Failure {
    /// No service would accept the text, for this reason.
    Text(String),
    /// The secret is empty, too long, or not of the kind asked for.
    Secret,
    /// Another command was faster. Nothing was changed.
    Superseded,
    /// It may have been changed; the store does not say.
    Unknown,
    Store(Error),
    /// The store is still empty, and may not be set up while the machine's
    /// clock is wrong.
    Clock,
}
impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Store(error)
    }
}

/// A configuration with what stands for the parts it does not have yet, so
/// that the rest can be checked.
pub(super) fn complete(budget: &Budget, text: &[u8]) -> Result<Vec<u8>, Failure> {
    let mut whole = Vec::new();
    let mut add = |part: &[u8]| {
        td_alloc::extend_from_slice_in(budget, &mut whole, part).map_err(|_| Error::Capacity)
    };
    add(text)?;
    // A text that cannot be read is left for the parser, which says why.
    if let Ok(has) = has(text) {
        if !has.smart_host {
            add(NO_HOST.as_bytes())?;
        }
        if !has.account {
            add(NO_ACCOUNT.as_bytes())?;
        }
    }
    Ok(whole)
}

/// One of an account's devices.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Device {
    pub id: DeviceId,
    pub label: String,
    pub created: i64,
    pub revoked: Option<i64>,
}

/// What an account and its first folders will be called in the store.
pub struct NewAccount {
    pub account: AccountId,
    inbox: [u8; 16],
    folders: [[u8; 16]; 4],
}

pub struct Owner<'a> {
    pub(super) store: Store<'a>,
    /// None after it was lost, until the next use.
    db: Option<Writer<'a, RoleSocket>>,
    entropy: SystemEntropy,
    pub epoch: StoreEpoch,
    end: Instant,
}

impl<'a> Owner<'a> {
    /// Open the store for changes that end by `end`. A store that is still
    /// empty is set up first, if the machine's `clock` can be used: the
    /// store remembers the latest time it has seen.
    pub fn open(store: Store<'a>, end: Instant, clock: bool) -> Result<Self, Failure> {
        let mut entropy = SystemEntropy::try_new().map_err(Error::from)?;
        let mut db = store.connect(Role::Owner, end, &mut entropy)?;
        let known = epoch(&mut db)?;
        let mut owner = Self {
            store,
            db: Some(db),
            entropy,
            epoch: StoreEpoch::from_bytes([0; 16]),
            end,
        };
        owner.epoch = match known {
            Some(epoch) => epoch,
            None if !clock => return Err(Failure::Clock),
            None => {
                let new = owner.random()?;
                match owner.change(&[("store_install", &[Arg::Value(Value::Bytes(&new))])]) {
                    Ok(()) => StoreEpoch::from_bytes(new),
                    // Another process was faster.
                    Err(Failure::Superseded) => epoch(owner.db()?)?.ok_or(Error::Corrupt)?,
                    Err(error) => return Err(error),
                }
            }
        };
        Ok(owner)
    }

    /// Begin anew, for changes that end by `end`.
    pub(super) fn over(&mut self, end: Instant) {
        self.db = None;
        self.end = end;
    }

    pub(super) fn db(&mut self) -> Result<&mut Writer<'a, RoleSocket>, Error> {
        if self.db.is_none() {
            let db = self
                .store
                .connect(Role::Owner, self.end, &mut self.entropy)?;
            self.db = Some(db);
        }
        self.db.as_mut().ok_or(Error::Invalid)
    }

    /// Read in one snapshot of the store this opened.
    pub(super) fn read<V>(
        &mut self,
        read: impl FnOnce(&mut Writer<'_, RoleSocket>) -> Result<V, snapshot::Error>,
    ) -> Result<V, Error> {
        let epoch = self.epoch;
        let read = at_epoch(self.db()?, epoch, read);
        self.kept(read)
    }

    fn upload(&mut self, content: Content<'_>) -> Result<[u8; 32], Error> {
        let end = self.end;
        let content = upload(
            self.db()?,
            (content.bytes, &content.digest),
            end,
            |_| Ok(()),
        );
        self.kept(content)
    }

    /// After an error the next use connects again: the connection may be what
    /// failed.
    pub(super) fn kept<V>(&mut self, outcome: Result<V, Error>) -> Result<V, Error> {
        if outcome.is_err() {
            self.db = None;
        }
        outcome
    }

    pub(super) fn random(&mut self) -> Result<[u8; 16], Error> {
        let mut id = [0; 16];
        self.entropy.fill(&mut id)?;
        Ok(id)
    }

    pub fn selected(&mut self) -> Result<Selected, Error> {
        let (budget, epoch) = (self.store.budget, self.epoch);
        let found = self.read(|db| {
            let Some(selection) = selection(db)? else {
                return Ok(None);
            };
            let text = text(db, budget, &selection.version)?;
            Ok(Some(Selected {
                text,
                generation: selection.generation,
                epoch,
            }))
        })?;
        if let Some(found) = found {
            return Ok(found);
        }
        let mut text = Buffer::filled(budget, EMPTY.len(), 0).map_err(|_| Error::Capacity)?;
        text.copy_from_slice(EMPTY);
        Ok(Selected {
            text,
            generation: 0,
            epoch,
        })
    }

    /// Store the password for the smart host. The answer is its name in a
    /// configuration.
    pub fn password(&mut self, password: &[u8]) -> Result<String, Failure> {
        let mut scratch = [0; material::PASSWORD_SCRATCH_BYTES];
        material::read(
            material::Kind::RelayPassword,
            &mut &password[..],
            &mut scratch,
        )
        .map_err(|_| Failure::Secret)?;
        self.secret(Kind::Password, password)
    }

    /// Store the certificates of who vouches for a smart host.
    pub fn authority(&mut self, certificates: &[u8]) -> Result<String, Failure> {
        TrustStore::from_pem(certificates).map_err(|_| Failure::Secret)?;
        self.secret(Kind::Authority, certificates)
    }

    fn secret(&mut self, kind: Kind, bytes: &[u8]) -> Result<String, Failure> {
        if bytes.is_empty() || bytes.len() > kind.most() {
            return Err(Failure::Secret);
        }
        let version = self.random()?;
        let name = MaterialVersion::from_bytes(version);
        // What can fail comes before the change.
        let name = format_in(self.store.budget, format_args!("{SECRET}{name}"))
            .map_err(|_| Error::Capacity)?;
        let own = Content::of(bytes)?;
        let content = self.upload(own)?;
        let epoch = self.epoch;
        self.change(&[(
            "material_add",
            &[
                Value::Bytes(&version),
                Value::Uint(u64::from(kind as u8)),
                Value::Uint(bytes.len() as u64),
                Value::Bytes(&own.digest),
                Value::Blob(&content),
                Value::Bytes(epoch.as_bytes()),
            ]
            .map(Arg::Value),
        )])?;
        Ok(name)
    }

    /// Name an account that is still to be made.
    pub fn new_account(&mut self) -> Result<NewAccount, Error> {
        Ok(NewAccount {
            account: AccountId::from_bytes(self.random()?),
            inbox: self.random()?,
            folders: [
                self.random()?,
                self.random()?,
                self.random()?,
                self.random()?,
            ],
        })
    }

    /// Select `text`, which names the account `new`, and make that account
    /// with its Inbox and the folders that td-mail files messages in, which
    /// it finds by their roles: both, or nothing.
    pub fn create_account(
        &mut self,
        old: &Selected,
        text: &[u8],
        machine: &Machine,
        new: &NewAccount,
    ) -> Result<(), Failure> {
        let (account, epoch, first) = (new.account, self.epoch, INITIAL_INBOX);
        // The Inbox is the first change, and each folder the one after.
        let folder = |ordinal, id, name, role| {
            [
                Value::Bytes(account.as_bytes()),
                Value::Uint(ordinal),
                Value::Bytes(id),
                Value::Text(name),
                Value::Text(role),
            ]
            .map(Arg::Value)
        };
        let account = [
            Value::Bytes(account.as_bytes()),
            Value::Bytes(&new.inbox),
            Value::Text(first.name),
            Value::Null,
            first.role.map_or(Value::Null, Value::Text),
            Value::Uint(u64::from(first.sort_order)),
            Value::Bool(first.subscribed),
            Value::Bytes(epoch.as_bytes()),
        ]
        .map(Arg::Value);
        let [archive, trash, drafts, sent] = &new.folders;
        let calls: [(_, &[_]); 5] = [
            ("account_create", &account),
            ("account_folder", &folder(2, archive, "Archive", "archive")),
            ("account_folder", &folder(3, trash, "Trash", "trash")),
            ("account_folder", &folder(4, drafts, "Drafts", "drafts")),
            ("account_folder", &folder(5, sent, "Sent", "sent")),
        ];
        self.publish(old, text, machine, Some(new.account), &calls, false)
    }

    /// Load `text` as the services will, with the secrets it names. The
    /// account `new` is made together with it.
    fn check(
        &mut self,
        text: &[u8],
        machine: &Machine,
        new: Option<AccountId>,
    ) -> Result<ResolvedProfile, Failure> {
        let budget = self.store.budget;
        let refused = |why: std::fmt::Arguments<'_>| {
            Failure::Text(format_in(budget, why).unwrap_or_default())
        };
        let whole = complete(budget, text)?;
        let mut named = |domain: &str| {
            let asked = machine.policy(budget, domain);
            let asked = asked.map_err(|_| edits::Error::Capacity)?;
            Ok(Some(asked.certificate))
        };
        let loaded =
            parse_with(budget, &whole, machine, &mut named).map_err(|error| match error {
                BuildError::Input(error) => refused(format_args!("{error}")),
                error => refused(format_args!("{error}")),
            })?;
        let has = has(text).map_err(|_| Error::Invalid)?;
        let roles = Roles::from_bits(Roles::JMAP | Roles::RELAY).ok_or(Error::Invalid)?;
        // What was asked for last, and whether the store has it.
        let mut asked = None;
        let loaded = prepare(budget, loaded, roles, &[], &mut |path, kind| {
            if !has.smart_host {
                return Secret::copy(budget, b"none");
            }
            asked = Some((kind, false));
            let version = path.strip_prefix(SECRET).ok_or(Error::NotFound)?;
            let version = MaterialVersion::parse(version).map_err(|_| Error::NotFound)?;
            let found = self.read(|db| secret(db, budget, "material", version, kind))?;
            let found = found.ok_or(Error::NotFound)?;
            asked = Some((kind, true));
            Ok(Secret::new(found))
        });
        let (configuration, _) = loaded.map_err(|unready| match (unready, asked) {
            (Unready::Store(error), _) => error.into(),
            (Unready::Trust, None | Some((Kind::Password, _))) => refused(format_args!(
                "this machine's list of certificate authorities cannot be used"
            )),
            (_, Some((kind, known))) => {
                let what = match kind {
                    Kind::Password => "password",
                    Kind::Authority => "authority",
                };
                let why = if known {
                    "cannot be used"
                } else {
                    "is not stored"
                };
                refused(format_args!("the smart host's {what} {why}"))
            }
            (_, None) => refused(format_args!("it names a file")),
        })?;
        let people = people(budget, &configuration).map_err(|error| match error {
            Error::Invalid => refused(format_args!("td-mail cannot be shown one of its names")),
            error => error.into(),
        })?;
        let known = |id| !has.account || Some(id) == new;
        for person in people.iter().filter(|person| !known(person.id)) {
            let args = [Arg::Value(Value::Bytes(person.id.as_bytes()))];
            if self
                .read(|db| singleton(db, "account_state", &args, |_| Ok(())))?
                .is_none()
            {
                let id = person.id;
                return Err(refused(format_args!("the store has no account {id}")));
            }
        }
        drop(people);
        Ok(configuration)
    }

    /// Select `text` instead of `old`, with what each service may read for
    /// it, unless a service could not work with it.
    pub fn select(
        &mut self,
        old: &Selected,
        text: &[u8],
        machine: &Machine,
    ) -> Result<(), Failure> {
        self.publish(old, text, machine, None, &[], false)
    }

    /// Select a configuration together with the changes that it needs, of
    /// which one makes the account `new`, and with the states of the
    /// certificates that it needs: that of the server itself only if the
    /// operator `accepts` the terms of its authority.
    pub(super) fn publish(
        &mut self,
        old: &Selected,
        text: &[u8],
        machine: &Machine,
        new: Option<AccountId>,
        first: &[(&'static str, &[Arg<'_>])],
        accepts: bool,
    ) -> Result<(), Failure> {
        // The generation alone may be the same in a store that was restored.
        if old.epoch != self.epoch {
            return Err(Failure::Superseded);
        }
        let budget = self.store.budget;
        let configuration = self.check(text, machine, new)?;
        let asked = asked(budget, text, machine).map_err(|_| Error::Invalid)?;
        if asked.len() > MAX_POLICIES {
            return Err(Error::Capacity.into());
        }
        let claims = self.claims(machine, &asked, accepts)?;
        let outbound = configuration.candidate().outbound();
        let relay = outbound.map_err(|_| Error::Corrupt)?;
        let relay = relay.relay().map_err(|_| Error::Corrupt)?;
        let mut secrets = [[0; 16]; 2];
        let mut used = 0;
        for path in [Some(relay.password_file), relay.ca_file]
            .into_iter()
            .flatten()
        {
            // It is not one of the store's while there is no smart host.
            let Some(version) = path.strip_prefix(SECRET) else {
                continue;
            };
            let version = MaterialVersion::parse(version).map_err(|_| Error::Invalid)?;
            *secrets.get_mut(used).ok_or(Error::Capacity)? = *version.as_bytes();
            used += 1;
        }
        let secrets = secrets.each_ref().map(|secret| Value::Bytes(secret));
        let secrets = secrets.get(..used).ok_or(Error::Capacity)?;

        let version = self.random()?;
        let own = Content::of(text)?;
        let content = self.upload(own)?;
        let epoch = self.epoch;
        let (version, digest) = (Value::Bytes(&version), Value::Bytes(&own.digest));
        let epoch = Value::Bytes(epoch.as_bytes());
        self.change(&[(
            "config_version_add",
            &[
                version,
                Value::Uint(text.len() as u64),
                digest,
                Value::Blob(&content),
                epoch,
            ]
            .map(Arg::Value),
        )])?;
        let new = Value::Uint(old.generation.checked_add(1).ok_or(Error::Capacity)?);
        // The web service shows those of the policies too.
        let mut certificates = [Value::Text(&machine.certificate); MAX_POLICIES + 1];
        for (slot, asked) in certificates.iter_mut().skip(1).zip(&asked) {
            *slot = Value::Text(&asked.certificate);
        }
        let shown = |login, count| {
            Ok::<_, Error>([
                Arg::Value(version),
                Arg::Value(Value::Text(login)),
                Arg::Array(certificates.get(..count).ok_or(Error::Capacity)?),
            ])
        };
        let old = Value::Uint(old.generation);
        let publish = [old, version, digest, epoch].map(Arg::Value);
        let clear = [new, version, epoch].map(Arg::Value);
        let prune = [Arg::Value(epoch)];
        let web = shown("td_mta_frontend", asked.len() + 1)?;
        let receive = shown("td_mta_receive", 1)?;
        let sends = [
            Arg::Value(version),
            Arg::Value(Value::Text("td_mta_relay")),
            Arg::Array(secrets),
        ];
        let mut calls = Vec::new();
        let selection: [(&'static str, &[_]); 6] = [
            ("selection_publish", &publish),
            ("bindings_clear", &clear),
            ("certificate_bindings_add", &web),
            ("certificate_bindings_add", &receive),
            ("material_bindings_add", &sends),
            ("materials_prune", &prune),
        ];
        let forget = [Value::Text(&machine.certificate), epoch].map(Arg::Value);
        let mut made = Vec::new();
        for claim in claims.iter().flatten() {
            td_alloc::push_in(budget, &mut made, claim.args(epoch)).map_err(|_| Error::Capacity)?;
        }
        // Those that no service shows any more go first, and leave room.
        let forget: Option<(_, &[_])> = claims.is_some().then_some(("acme_forget", &forget));
        let made = made.iter().map(|args| ("acme_claim", args.as_slice()));
        for call in first
            .iter()
            .chain(&selection)
            .copied()
            .chain(forget)
            .chain(made)
        {
            // A call takes no empty list.
            if used > 0 || call.0 != "material_bindings_add" {
                td_alloc::push_in(budget, &mut calls, call).map_err(|_| Error::Capacity)?;
            }
        }
        self.change(&calls)
    }

    /// The policies that the domains in `text` announce, as the web service
    /// answers them.
    pub fn policies(&self, text: &[u8], machine: &Machine) -> Result<Vec<Policy>, Failure> {
        let budget = self.store.budget;
        let whole = complete(budget, text)?;
        let mut named = |domain: &str| {
            let asked = machine.policy(budget, domain);
            let asked = asked.map_err(|_| edits::Error::Capacity)?;
            Ok(Some(asked.certificate))
        };
        let loaded = parse_with(budget, &whole, machine, &mut named).map_err(|_| Error::Corrupt)?;
        let policies = loaded.candidate().with_graph(|records, text| {
            let view = records.view(text).map_err(|_| Error::Corrupt)?;
            mta_sts::policies(budget, view)
        });
        Ok(policies.map_err(|_| Error::Corrupt)??)
    }

    /// Let a new device sign in to `account`. Its password is not stored.
    pub fn create_device(&mut self, account: AccountId, label: &str) -> Result<Creation, Failure> {
        let now = self.db()?.now().map_err(super::service::client_error);
        let now = self.kept(now)?;
        let now = u64::try_from(now).map_err(|_| Error::Invalid)?;
        let new = prepare_creation(account, label, now).map_err(|_| Error::Invalid)?;
        let epoch = self.epoch;
        self.change(&[(
            "device_create",
            &[
                Value::Bytes(account.as_bytes()),
                Value::Bytes(new.credential.id.as_bytes()),
                Value::Bytes(&new.credential.salt),
                Value::Bytes(&new.credential.verifier),
                Value::Text(new.label.as_str()),
                Value::Time(new.created),
                Value::Bytes(epoch.as_bytes()),
            ]
            .map(Arg::Value),
        )])?;
        Ok(new)
    }

    /// The devices of `account`, those that were revoked in the last thirty
    /// days included.
    pub fn devices(&mut self, account: AccountId) -> Result<Vec<Device>, Error> {
        let budget = self.store.budget;
        self.read(|db| {
            let old = db
                .now()
                .map_err(snapshot::Error::Client)?
                .saturating_sub(DEVICE_MS);
            let mut devices = Vec::new();
            let mut first = Some([0; 16]);
            while let Some(from) = first.take() {
                let args = [Value::Bytes(account.as_bytes()), Value::Bytes(&from)].map(Arg::Value);
                let mut last = from;
                let extent = snapshot::page(db, "device_list", &args, |row| {
                    last = id(row, 0)?;
                    let (Some(Value::Text(label)), Some(Value::Time(created))) =
                        (row.get(1), row.get(2))
                    else {
                        return Err(snapshot::Error::Integrity);
                    };
                    let revoked = match row.get(3) {
                        Some(Value::Time(at)) if at < old => return Ok(()),
                        Some(Value::Time(at)) => Some(at),
                        _ => None,
                    };
                    let device = Device {
                        id: DeviceId::from_bytes(last),
                        label: td_alloc::string_in(budget, label)
                            .map_err(super::service::capacity)?,
                        created,
                        revoked,
                    };
                    td_alloc::push_in(budget, &mut devices, device)
                        .map_err(super::service::capacity)
                })?;
                if extent == Extent::Cut {
                    first = successor(last);
                }
            }
            Ok(devices)
        })
    }

    /// Never let `device` sign in again. False says that it could not
    /// before, or that there is no such device.
    pub fn revoke_device(&mut self, account: AccountId, device: DeviceId) -> Result<bool, Failure> {
        let args = [account.as_bytes(), device.as_bytes()].map(|id| Arg::Value(Value::Bytes(id)));
        let active = self.read(|db| {
            singleton(db, "device_credential", &args, |row| {
                Ok(matches!(row.get(2), Some(Value::Null)))
            })
        })?;
        if active != Some(true) {
            return Ok(false);
        }
        let epoch = self.epoch;
        self.change(&[(
            "device_revoke",
            &[
                Value::Bytes(account.as_bytes()),
                Value::Bytes(device.as_bytes()),
                Value::Bytes(epoch.as_bytes()),
            ]
            .map(Arg::Value),
        )])?;
        Ok(true)
    }

    /// Make one transaction of `calls`. Nothing that can fail comes between
    /// knowing what became of it and returning that.
    pub(super) fn change(&mut self, calls: &[(&'static str, &[Arg<'_>])]) -> Result<(), Failure> {
        let (budget, end) = (self.store.budget, self.end);
        let db = self.db()?;
        let mut all = Vec::new();
        for &(name, args) in calls {
            let statement = db.statement(name).ok_or(Error::Corrupt)?;
            td_alloc::push_in(budget, &mut all, CallIn { statement, args })
                .map_err(|_| Error::Capacity)?;
        }
        match db.publish(&all, until(end), |_, _| ()) {
            Ok(()) => Ok(()),
            Err(Refused::Unknown { pending, .. }) => {
                self.db = None;
                match self.store.settle(&pending, end, &mut self.entropy) {
                    Ok(()) => Ok(()),
                    Err(Stop::Again) => Err(Error::Busy.into()),
                    Err(Stop::Unknown) => Err(Failure::Unknown),
                    Err(Stop::Refused(error)) => Err(error.into()),
                }
            }
            Err(Refused::Aborted {
                reason: AbortReason::Constraint(abort::STALE | abort::CONFLICT),
                ..
            }) => Err(Failure::Superseded),
            Err(refused) => self.kept(Err(refusal(refused))).map_err(Failure::from),
        }
    }
}
