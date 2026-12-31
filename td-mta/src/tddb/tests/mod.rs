//! The mail service against a real, fresh store.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
use super::{
    publish::{Content, Stop},
    view::View,
    Api, Backend, Limits, MailSchema, Quotas, RoleSocket, Selection, Sending, Service, Store,
};
use crate::{
    admission::{logical, timers::NetworkLimits, DiskLimits, ViewMode, WorkLimits},
    clock::RuntimeClock,
    config::{
        endpoint::Origin,
        identities::AccountView,
        preimage,
        routing::{AliasSlot, Builder, DomainSlot, Routing},
        syntax::Location,
    },
    device_credentials::{self, DevicePassword, Presented},
    dkim, dmarc,
    http_auth::BasicCredentials,
    http_request::Framing,
    https_api::Request,
    https_api_storage::RequestMemory,
    https_download::Failure as Unserved,
    https_upload::Backend as _,
    identity_catalog::Catalog,
    ids::{AccountId, DeviceId, EmailId, IdentityId, MailboxId, StoreEpoch},
    jmap_session::{Concurrency, Session as JmapSession},
    ownership::SlotState,
    ports::{Clock, CommitFailure, Deadline, Error, FlushProgress, IoProgress, Transport},
    sender_authentication::Observed,
    smtp_receiving::Control,
    smtp_session::{Pending, Session, Settings},
    smtp_storage::{Begin, Failure as Refusal, Job, Storage},
    spf,
    storage::{EmailQuery, EmailScope},
    store_fs::{tests::Fixture, RequestSpool, ResponseCoordinator},
    tls_policy::tests::https_tests::base64,
    wire,
};
use std::{
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};
use td_alloc::{Alloc, Budget};
use td_crypto::{Crypto, Digest, Provider, SystemEntropy};
use td_db_client::{
    client,
    wire::{AbortReason, Answer, Arg, CallIn},
};
use td_db_types::Value;
use td_json::{json, Json};
use td_mta_schema::write::{Failure, Role, Writer};

mod answering;
mod blobs;
mod certificate;
mod changes;
mod copying;
mod drafts;
mod following;
mod lasting;
mod meanwhile;
mod moving;
mod policies;
mod relay;
mod relaying;
mod reported;
mod search;
mod sending;
mod serving;
mod settings;
mod signin;
mod size;
mod standing;
mod step;
mod store_server;
mod whole;
use relay::{Cut, Relay};
use store_server::Store as Server;

const EPOCH: [u8; 16] = [7; 16];
const CONFIGURATION: &[u8] = b"configuration";
const VERSION: [u8; 16] = [9; 16];
const ALICE: AccountId = AccountId::from_bytes([1; 16]);
const BOB: AccountId = AccountId::from_bytes([2; 16]);
const HOST: &str = "mx.example.test";
const IDENTITY: IdentityId = IdentityId::from_bytes([10; 16]);
const MESSAGE: &str = "From: Carol <carol@sender.test>\r\n\
To: alice@example.test\r\n\
Subject: Lunch\r\n\
Message-ID: <first@sender.test>\r\n\r\n\
At noon?\r\n";

/// How Alice sends: as herself, over one smart host.
fn sending() -> Sending<'static> {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    let catalog = CATALOG.get_or_init(|| {
        let _lock = preimage::tests::lock();
        let configuration = preimage::tests::BASE
            .replace(&"a".repeat(32), &"01".repeat(16))
            .replace(&"b".repeat(32), &"0a".repeat(16))
            .replace("main@example.test", "alice@example.test");
        Catalog::prepare(&preimage::tests::resolved(&configuration), &Provider).unwrap()
    });
    Sending {
        catalog,
        identities: &[(IDENTITY, "alice@example.test")],
        route: "smarthost",
    }
}

fn budget() -> Budget {
    Budget::new(512 << 20).unwrap()
}

/// The two locks of whoever loads configurations. The TLS tests take them in
/// this order, so the other one ends in a deadlock.
fn alone() -> [std::sync::MutexGuard<'static, ()>; 2] {
    let generations = crate::generations::TEST_CONSTRUCTION_LOCK.lock();
    let generations = generations.unwrap_or_else(std::sync::PoisonError::into_inner);
    [generations, preimage::tests::lock()]
}

fn connect<'a>(
    mail: &'a MailSchema,
    run: &Path,
    role: Role,
    budget: &Budget,
) -> Writer<'a, RoleSocket> {
    let mut entropy = SystemEntropy::try_new().unwrap();
    let job = Instant::now() + Duration::from_secs(300);
    mail.connect(run, role, job, budget, &mut entropy)
        .unwrap()
        .0
}

fn call(db: &mut Writer<'_, RoleSocket>, name: &str, args: &[Value<'_>]) -> Result<(), Failure> {
    let args: Vec<_> = args.iter().copied().map(Arg::Value).collect();
    let calls = [CallIn {
        statement: db.statement(name).unwrap(),
        args: &args,
    }];
    db.publish(&calls, |_| 5000, |_, _| ())
}

/// Give the store a new epoch, as opening a restored one does.
fn renew_epoch(store: Store<'_>, accounts: &[AccountId]) {
    let mut db = connect(store.schema, store.run, Role::Owner, store.budget);
    let epoch = super::service::epoch(&mut db).unwrap().unwrap();
    let old = Value::Bytes(epoch.as_bytes());
    call(&mut db, "maintenance_enter", &[old]).unwrap();
    for account in accounts {
        let account = Value::Bytes(account.as_bytes());
        call(&mut db, "recovery_account", &[old, account]).unwrap();
    }
    let mut new = *epoch.as_bytes();
    new[0] ^= 1;
    call(&mut db, "recovery_release", &[old, Value::Bytes(&new)]).unwrap();
}

/// A store with a selected configuration, the accounts of Alice and Bob,
/// and two devices of Alice and one of Bob.
struct Site {
    mail: MailSchema,
    budget: Budget,
    store: Server,
    run: PathBuf,
    password: DevicePassword,
    phone: DevicePassword,
    bobs: DevicePassword,
    /// The number of the selected configuration.
    selected: AtomicU64,
    epoch: [u8; 16],
    quotas: Quotas,
}

impl Site {
    fn new() -> Self {
        Self::with(td_mta_schema::SCHEMA)
    }

    fn with(schema: &'static str) -> Self {
        Self::on(schema, Server::create(schema))
    }

    fn on(schema: &'static str, mut store: Server) -> Self {
        use Value::{Blob, Bool, Bytes, Null, Text, Time, Uint};
        let budget = budget();
        let mail = MailSchema::parse(schema, &budget).unwrap();
        store.start();
        let mut entropy = SystemEntropy::try_new().unwrap();
        let (device, password) = device_credentials::generate(ALICE, &mut entropy).unwrap();
        let (second, phone) = device_credentials::generate(ALICE, &mut entropy).unwrap();
        let (other, bobs) = device_credentials::generate(BOB, &mut entropy).unwrap();
        let mut db = connect(&mail, &store.run(), Role::Owner, &budget);
        call(&mut db, "store_install", &[Bytes(&EPOCH)]).unwrap();
        let text = CONFIGURATION;
        let mut hash = Provider.sha256().unwrap();
        hash.update(text).unwrap();
        let sum = hash.finish().unwrap();
        db.blob_begin(text.len() as u64, &sum, 5000).unwrap();
        db.blob_data(text).unwrap();
        let content = db.blob_end().unwrap();
        let version = [
            Bytes(&VERSION),
            Uint(text.len() as u64),
            Bytes(&sum),
            Blob(&content),
            Bytes(&EPOCH),
        ];
        call(&mut db, "config_version_add", &version).unwrap();
        let select = [Uint(0), Bytes(&VERSION), Bytes(&sum), Bytes(&EPOCH)];
        call(&mut db, "selection_publish", &select).unwrap();
        for account in [ALICE, BOB] {
            let create = [
                Bytes(account.as_bytes()),
                Bytes(&[5; 16]),
                Text("Inbox"),
                Null,
                Text("inbox"),
                Uint(0),
                Bool(true),
                Bytes(&EPOCH),
            ];
            call(&mut db, "account_create", &create).unwrap();
        }
        for (account, device) in [(ALICE, device), (ALICE, second), (BOB, other)] {
            let create = [
                Bytes(account.as_bytes()),
                Bytes(device.id.as_bytes()),
                Bytes(&device.salt),
                Bytes(&device.verifier),
                Text("laptop"),
                Time(0),
                Bytes(&EPOCH),
            ];
            call(&mut db, "device_create", &create).unwrap();
        }
        drop(db);
        Self {
            run: store.run(),
            mail,
            budget,
            store,
            password,
            phone,
            bobs,
            selected: AtomicU64::new(1),
            epoch: EPOCH,
            quotas: Quotas {
                body_bytes: 1 << 30,
                blob_count: 100_000,
                upload_bytes: 1 << 20,
                queue_bytes: 1 << 28,
                queue_submissions: 1000,
            },
        }
    }

    fn service(&self) -> Service<'_> {
        self.service_at(self.epoch)
    }

    fn service_at(&self, epoch: [u8; 16]) -> Service<'_> {
        Service {
            store: Store {
                schema: &self.mail,
                run: &self.run,
                budget: &self.budget,
            },
            epoch: StoreEpoch::from_bytes(epoch),
            selection: Selection {
                generation: self.selected.load(Ordering::SeqCst),
                version: VERSION,
            },
            quotas: self.quotas,
        }
    }
}

/// The schema with other limits: in each query named, the first text of the
/// two is replaced by the second.
fn limited(queries: &[(&str, &str, &str)]) -> &'static str {
    let mut schema = String::from(td_mta_schema::SCHEMA);
    for (name, limit, other) in queries {
        let start = schema.find(&format!("\nquery {name}(")).unwrap();
        let end = start + schema[start..].find("\n}").unwrap();
        let query = &schema[start..end];
        assert_eq!(query.matches(limit).count(), 1, "{name}");
        let query = query.replace(limit, other);
        schema.replace_range(start..end, &query);
    }
    schema.leak()
}

fn routing<V>(run: impl FnOnce(&Routing<'_>) -> V) -> V {
    let (mut text, mut domains) = ([0; 1024], [DomainSlot::EMPTY; 1]);
    let mut aliases = [AliasSlot::EMPTY; 2];
    let at = Location {
        line: NonZeroU32::new(1).unwrap(),
        column: 1,
    };
    let mut routes = Builder::new(&mut text, &mut domains, &mut aliases).unwrap();
    routes.account(ALICE, at).unwrap();
    routes.account(BOB, at).unwrap();
    routes.postmaster(ALICE, at).unwrap();
    routes.domain("example.test", at).unwrap();
    routes.alias("alice@example.test", ALICE, at).unwrap();
    routes.alias("bob@example.test", BOB, at).unwrap();
    run(&routes.finish().unwrap())
}

/// The last SMTP reply to `mail`, sent as one transaction.
fn send(
    service: Service<'_>,
    to: &[&str],
    mail: &str,
    mut observed: Option<Observed>,
    milliseconds: u64,
) -> String {
    let clock = Arc::new(RuntimeClock::new());
    let limits = Limits {
        message_bytes: crate::limits::MAX_MESSAGE_BYTES,
        header_bytes: 256 << 10,
        recipients: 100,
        work: WorkLimits::default(),
    };
    let accounts = [ALICE, BOB];
    let backend = Backend::new(service, &accounts, limits, clock.clone(), 1).unwrap();
    let now = clock.sample().unwrap().monotonic;
    let deadline = Deadline::after(now, milliseconds).unwrap();
    let mut entropy = SystemEntropy::try_new().unwrap();
    let mut input = String::from("EHLO sender.test\r\nMAIL FROM:<carol@sender.test>\r\n");
    for address in to {
        input += &format!("RCPT TO:<{address}>\r\n");
    }
    input += &format!("DATA\r\n{mail}.\r\n");
    routing(|routes| {
        let allocation = Alloc::UNLIMITED;
        let settings = Settings {
            allocation: &allocation,
            hostname: HOST,
            message_bytes: limits.message_bytes,
            trace_bytes: crate::smtp_storage::trace_allowance(HOST).unwrap(),
            recipients: limits.recipients,
            starttls: false,
        };
        let mut session = Session::new(routes, settings).unwrap();
        let (mut rest, mut job, mut last) = (input.as_bytes(), None, String::new());
        loop {
            match session.pending() {
                Pending::Input if rest.is_empty() => return last,
                Pending::Input => {
                    let used = session.feed(rest).unwrap();
                    rest = &rest[used..];
                }
                Pending::Reply { bytes, .. } => {
                    last = String::from_utf8(bytes.to_vec()).unwrap();
                    session.reply_sent().unwrap();
                    if last.starts_with(['4', '5']) {
                        return last;
                    }
                }
                Pending::Recipient {
                    account,
                    declared_bytes,
                } => {
                    let check = backend.recipient(account, declared_bytes, deadline);
                    let check = check.map_err(|_| Error::Busy);
                    session.recipient_checked(check).unwrap();
                }
                Pending::BeginData { .. } => {
                    let begin = Begin {
                        admission: Alloc::UNLIMITED,
                        config_generation: 1,
                        peer: "192.0.2.1".parse().unwrap(),
                        tls: crate::format::row::ReceiptTls::Plain,
                        clock: clock.clone(),
                        session: &session,
                        header_bytes: limits.header_bytes,
                        deadline,
                    };
                    let begun = backend.begin(begin, &mut entropy);
                    let ready = begun.map(|begun| job = Some(begun));
                    session.data_ready(ready.map_err(|_| Error::Busy)).unwrap();
                }
                Pending::Data(bytes) => {
                    job.as_mut().unwrap().write(bytes).unwrap();
                    session.data_written(Ok(())).unwrap();
                }
                Pending::Commit => {
                    let mut job = job.take().unwrap();
                    match observed.take() {
                        Some(observed) => job.prepare_authenticated(deadline, observed),
                        None => job.prepare(deadline),
                    }
                    .unwrap();
                    let outcome = match job.commit() {
                        Ok(completion) => completion.outcome,
                        Err(Refusal::Refused(error)) => Err(CommitFailure::Rejected(error)),
                        Err(other) => panic!("{other:?}"),
                    };
                    session.committed(outcome).unwrap();
                }
                other => panic!("{other:?}"),
            }
        }
    })
}

fn deliver(service: Service<'_>, to: &[&str], mail: &str) {
    let reply = send(service, to, mail, None, 30_000);
    assert!(reply.starts_with("250 "), "{reply}");
}

/// A client that has sent all of its request, of which this much is still to
/// be read, and keeps the response.
struct Wire<'a>(&'a [u8], Vec<u8>);
impl Transport for Wire<'_> {
    fn read(&mut self, output: &mut [u8]) -> Result<IoProgress, Error> {
        let count = self.0.len().min(output.len());
        output[..count].copy_from_slice(&self.0[..count]);
        self.0 = &self.0[count..];
        Ok(IoProgress::Bytes(count))
    }
    fn write(&mut self, bytes: &[u8]) -> Result<IoProgress, Error> {
        self.1.extend_from_slice(bytes);
        Ok(IoProgress::Bytes(bytes.len()))
    }
    fn flush(&mut self) -> Result<FlushProgress, Error> {
        Ok(FlushProgress::Complete)
    }
    fn close(&mut self) -> Result<FlushProgress, Error> {
        Ok(FlushProgress::Complete)
    }
    fn abort(&mut self) {}
}

impl Wire<'_> {
    /// The body of the response, which says that all went well.
    fn body(&self) -> &[u8] {
        let split = self.1.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = std::str::from_utf8(&self.1[..split]).unwrap();
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        &self.1[split + 4..]
    }
}

fn local(id: impl wire::LocalId) -> String {
    let mut text = [0; wire::IdKind::WIRE_BYTES];
    wire::encode_id(id, &mut text).unwrap().to_owned()
}

/// What `run` does with Alice's web service, as her device with `password`.
fn web<V>(
    service: Service<'_>,
    password: &[u8],
    run: impl FnOnce(&Api<'_, '_, '_>, DeviceId, &BasicCredentials, Deadline) -> V,
) -> V {
    let files = Fixture::new();
    let mut root = files.locked();
    let clock = Arc::new(RuntimeClock::new());
    let now = clock.sample().unwrap().monotonic;
    let deadline = Deadline::after(now, 60_000).unwrap();
    let spool = RequestSpool::open(&mut root, clock.clone(), deadline).unwrap();
    let resources = crate::limits::Limits {
        smtp_recipients: 1000,
        ..Default::default()
    };
    let resources = resources.plan().unwrap();
    let plan = DiskLimits::default()
        .plan(
            &resources,
            WorkLimits::default(),
            ViewMode::OnlineBackground,
        )
        .unwrap();
    let mut states = [const { SlotState::EMPTY }; 4];
    let mut cells = [const { logical::Cell::EMPTY }; 4];
    let responses =
        ResponseCoordinator::new(spool, &plan, &mut states, &mut cells, clock.clone()).unwrap();
    let session = JmapSession::mail_submission(
        Origin::parse_jmap("https://mail.example.test").unwrap(),
        AccountView {
            id: ALICE,
            username: "alice",
            name: "Alice",
        },
        &resources,
        Concurrency {
            uploads: 1,
            requests: 1,
        },
    )
    .unwrap();
    let api = Api {
        service,
        account: ALICE,
        responses: &responses,
        resources: &resources,
        memory: &RequestMemory::new(&resources).unwrap(),
        session: &session,
        sending: Some(&sending()),
        response_maximum: plan.disk().response_bytes,
        admission: &plan,
        clock: &clock,
        timeouts: &NetworkLimits::default().plan(&plan).unwrap(),
    };
    let login = base64(&[b"alice:".as_slice(), password].concat());
    let credentials = crate::http_auth::parse_basic(Some(&format!("Basic {login}"))).unwrap();
    let device = Presented::parse(password).unwrap().id();
    run(&api, device, &credentials, deadline)
}

/// The body of the answer to `calls` on Alice's account.
fn request(service: Service<'_>, password: &[u8], calls: Json) -> Result<Json, Error> {
    let body = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail",
            "urn:ietf:params:jmap:submission"],
        "methodCalls": calls,
    });
    post(service, password, body)
}

fn post(service: Service<'_>, password: &[u8], body: Json) -> Result<Json, Error> {
    let body = body.to_string();
    // Of a body the head's reader sees only the beginning.
    let (first, rest) = body.as_bytes().split_at(body.len().min(1024));
    web(service, password, |api, device, credentials, deadline| {
        let request = Request {
            keep_alive: false,
            device,
            credentials,
            framing: Framing::Length(body.len() as u64),
            prefix: first,
            expect_continue: false,
            deadline,
        };
        let mut wire = Wire(rest, Vec::new());
        match api.api(request, &mut wire, &Control::default()) {
            Ok(_) => Ok(td_json::parse_slice(wire.body()).unwrap()),
            Err(Unserved::Before(error)) => Err(error),
            Err(error) => panic!("{error:?}"),
        }
    })
}

/// The methods' answers to one request of Alice's device.
fn jmap(site: &Site, calls: Json) -> Vec<Json> {
    let body = request(site.service(), site.password.expose(), calls).unwrap();
    let answers = &body["methodResponses"];
    (0..answers.as_array().unwrap().len())
        .map(|index| answers[index][1].clone())
        .collect()
}

/// What `read` finds in one snapshot of the mail of `account`.
fn view<V>(site: &Site, account: AccountId, read: impl FnOnce(&mut View<'_, '_>) -> V) -> V {
    let mut entropy = SystemEntropy::try_new().unwrap();
    let password = if account == ALICE {
        &site.password
    } else {
        &site.bobs
    };
    let device = Presented::parse(password.expose()).unwrap();
    let end = Instant::now() + Duration::from_secs(300);
    site.service()
        .view(account, &device, end, &mut entropy, read)
        .unwrap()
}

/// Alice's emails in `scope`, a page at a time, and the total the store counts.
fn all(site: &Site, scope: EmailScope, ascending: bool, limit: usize) -> (Vec<EmailId>, u64) {
    view(site, ALICE, |view| {
        let mut ids = Vec::new();
        loop {
            let page = view
                .query(EmailQuery {
                    scope,
                    after: None,
                    before: None,
                    ascending,
                    position: ids.len() as u64,
                    limit,
                    calculate_total: true,
                })
                .unwrap();
            ids.extend(&page.ids);
            if !page.has_more {
                return (ids, page.total.unwrap());
            }
        }
    })
}

fn total(site: &Site, account: AccountId) -> u64 {
    let folders = view(site, account, |view| view.mailboxes().unwrap());
    folders
        .iter()
        .map(|folder| folder.counts.total_emails)
        .sum()
}

/// What Alice's account holds: bytes, messages, bytes of uploads, bytes and
/// messages handed in to be sent.
fn holdings(site: &Site) -> [u64; 5] {
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    td_mta_schema::snapshot::service(&mut db, 5000, &EPOCH, |db| {
        let args = [Arg::Value(Value::Bytes(ALICE.as_bytes()))];
        td_mta_schema::snapshot::singleton(db, "account_usage", &args, |row| {
            Ok(std::array::from_fn(|column| match row.get(column) {
                Some(Value::Uint(value)) => value,
                other => panic!("{other:?}"),
            }))
        })
    })
    .unwrap()
    .unwrap()
}

/// The bytes and messages Alice's account holds.
fn usage(site: &Site) -> [u64; 2] {
    let [bytes, messages, ..] = holdings(site);
    [bytes, messages]
}

#[test]
fn the_schema_and_its_digest_cover_the_same_bytes() {
    let budget = budget();
    let mail = MailSchema::load(&budget).unwrap();
    assert_eq!(mail.schema().store(), "mail");
    for role in [
        Role::Frontend,
        Role::Receive,
        Role::Relay,
        Role::Acme,
        Role::Upkeep,
        Role::Owner,
    ] {
        assert!(mail.schema().role(role.name()).is_some());
    }
    let mut hash = Provider.sha256().unwrap();
    for part in [
        include_bytes!("../../../../td-mta-schema/mail.tdb").as_slice(),
        include_bytes!("../../../../td-mta-schema/statements.tdb"),
    ] {
        hash.update(part).unwrap();
    }
    assert_eq!(mail.digest(), &hash.finish().unwrap());
    let small = Budget::new(4096).unwrap();
    assert!(matches!(MailSchema::load(&small), Err(Error::Capacity)));
}

#[test]
fn only_the_owner_installs_the_store_and_a_restart_keeps_it() {
    let budget = budget();
    let mail = MailSchema::load(&budget).unwrap();
    let mut store = Server::create(td_mta_schema::SCHEMA);
    store.start();
    let install = |role| {
        let mut db = connect(&mail, &store.run(), role, &budget);
        call(&mut db, "store_install", &[Value::Bytes(&EPOCH)])
    };
    for role in [Role::Frontend, Role::Receive, Role::Relay, Role::Upkeep] {
        let denied = client::Error::Refused(client::Refusal::Denied);
        assert_eq!(install(role), Err(Failure::Client(denied)), "{role:?}");
    }
    assert_eq!(install(Role::Owner), Ok(()));
    store.stop();
    store.start();
    let mut db = connect(&mail, &store.run(), Role::Owner, &budget);
    let read = td_mta_schema::snapshot::service(&mut db, 5000, &EPOCH, |_| Ok(()));
    assert!(read.is_ok(), "{read:?}");
    let other = td_mta_schema::snapshot::service(&mut db, 5000, &[8; 16], |_| Ok(()));
    assert_eq!(other, Err(td_mta_schema::snapshot::Error::Epoch));
}

#[test]
fn a_message_received_by_smtp_is_read_by_jmap() {
    let mut site = Site::new();
    deliver(
        site.service(),
        &["alice@example.test", "bob@example.test"],
        MESSAGE,
    );
    let reply = "From: dave@sender.test\r\nSubject: Re: Lunch\r\n\
        In-Reply-To: <first@sender.test>\r\n\r\nYes.\r\n";
    deliver(site.service(), &["alice@example.test"], reply);
    site.store.stop();
    site.store.start();

    let account = local(ALICE);
    let answers = jmap(
        &site,
        json!([
            ["Mailbox/get", {"accountId": account, "ids": null}, "0"],
            ["Email/query", {
                "accountId": account,
                "filter": {"inMailbox": local(MailboxId::from_bytes([5; 16]))},
                "sort": [{"property": "receivedAt", "isAscending": true}],
                "calculateTotal": true
            }, "1"],
            ["Email/get", {
                "accountId": account,
                "#ids": {"resultOf": "1", "name": "Email/query", "path": "/ids"},
                "properties": ["threadId", "mailboxIds", "keywords", "subject", "from",
                    "textBody", "bodyValues"],
                "fetchTextBodyValues": true
            }, "2"]
        ]),
    );
    let [folders, found, emails] = answers.as_slice() else {
        panic!("{answers:?}");
    };
    let inbox = &folders["list"][0];
    assert_eq!(inbox["role"], json!("inbox"));
    assert_eq!(inbox["totalEmails"], json!(2));
    assert_eq!(inbox["unreadEmails"], json!(2));
    assert_eq!(inbox["totalThreads"], json!(1));
    assert_eq!(found["total"], json!(2));
    let (first, second) = (&emails["list"][0], &emails["list"][1]);
    assert_eq!(first["subject"], json!("Lunch"));
    assert_eq!(first["from"][0]["email"], json!("carol@sender.test"));
    assert_eq!(
        first["mailboxIds"],
        json!({inbox["id"].as_str().unwrap(): true})
    );
    assert_eq!(first["keywords"], json!({}));
    let part = first["textBody"][0]["partId"].as_str().unwrap();
    assert_eq!(first["bodyValues"][part]["value"], json!("At noon?\n"));
    assert_eq!(second["subject"], json!("Re: Lunch"));
    assert_eq!(second["threadId"], first["threadId"]);

    let (state, second) = (emails["state"].clone(), second["id"].clone());
    let thread = first["threadId"].clone();
    deliver(site.service(), &["alice@example.test"], MESSAGE);
    let answers = jmap(
        &site,
        json!([
            ["Email/changes", {"accountId": account, "sinceState": state}, "0"],
            ["Mailbox/get", {"accountId": account, "ids": []}, "1"],
            ["Thread/get", {"accountId": account, "ids": [thread]}, "2"],
        ]),
    );
    let created = answers[0]["created"].as_array().unwrap();
    assert_eq!((created.len(), &answers[0]["updated"]), (1, &json!([])));
    assert_eq!(answers[1]["list"], json!([]));
    let together = answers[2]["list"][0]["emailIds"].as_array().unwrap();
    assert_eq!(together[1..], [second, created[0].clone()]);
}

#[test]
fn only_the_devices_own_password_shows_mail() {
    let site = Site::new();
    let calls = || json!([["Core/echo", {}, "0"]]);
    let password = site.password.expose();
    assert!(request(site.service(), password, calls()).is_ok());
    for index in [0, 96] {
        // Another device, then another secret.
        let mut wrong = password.to_vec();
        wrong[index] = if wrong[index] == b'0' { b'1' } else { b'0' };
        let answer = request(site.service(), &wrong, calls());
        assert_eq!(answer, Err(Error::Forbidden));
    }
}

#[test]
fn deliveries_to_one_account_at_once_all_succeed() {
    const EACH: usize = 80;
    let site = Site::new();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..EACH {
                    deliver(site.service(), &["alice@example.test"], MESSAGE);
                }
            });
        }
    });
    let inbox = EmailScope::Mailbox(MailboxId::from_bytes([5; 16]));
    for scope in [EmailScope::All, inbox] {
        let (up, total) = all(&site, scope, true, 1024);
        assert_eq!((up.len(), total), (4 * EACH, 4 * EACH as u64));
        for (ascending, limit) in [(true, 100), (false, 1024), (false, 100)] {
            let (mut ids, total) = all(&site, scope, ascending, limit);
            assert_eq!(total, 4 * EACH as u64);
            if ascending {
                assert_eq!(ids, up);
            }
            let mut sorted = up.clone();
            ids.sort();
            sorted.sort();
            assert_eq!(ids, sorted, "{ascending} {limit}");
        }
    }
}

#[test]
fn a_delivery_waits_for_the_other_uploads() {
    let site = Site::new();
    let run = site.store.run();
    let others: Vec<_> = (0..4u8)
        .map(|n| {
            let mut db = connect(&site.mail, &run, Role::Receive, &site.budget);
            db.blob_begin(1, &[n; 32], 300_000).unwrap();
            db
        })
        .collect();
    // They have all places of the role, so its time runs out.
    let reply = send(site.service(), &["alice@example.test"], MESSAGE, None, 1500);
    assert!(reply.starts_with("451 "), "{reply}");
    std::thread::scope(|scope| {
        scope.spawn(|| deliver(site.service(), &["alice@example.test"], MESSAGE));
        std::thread::sleep(Duration::from_millis(1000));
        drop(others);
    });
    assert_eq!(total(&site, ALICE), 1);
}

#[test]
fn a_delivery_keeps_no_upload_while_it_waits_long_for_another() {
    let site = Site::new();
    let run = site.store.run();
    let mut tight = site.service();
    let both = ["alice@example.test", "bob@example.test"];
    let mail = format!("{MESSAGE}{}\r\n", "x".repeat(900));
    deliver(tight, &both[..1], &mail);
    tight.quotas.body_bytes = usage(&site)[0] + 100;
    let others: Vec<_> = (0..3u8)
        .map(|n| {
            let mut db = connect(&site.mail, &run, Role::Receive, &site.budget);
            db.blob_begin(1, &[n; 32], 300_000).unwrap();
            db
        })
        .collect();
    // It gets the last place for the message and none for Alice's notice.
    let began = Instant::now();
    let reply = send(tight, &both, &mail, None, 300_000);
    assert!(reply.starts_with("451 "), "{reply}");
    assert!(began.elapsed() < Duration::from_secs(200));
    drop(others);
    deliver(tight, &both, &mail);
    assert_eq!((total(&site, ALICE), total(&site, BOB)), (2, 1));
}

#[test]
fn a_lost_connection_stores_the_message_once() {
    let mut site = Site::new();
    let run = site.run.clone();
    for (count, cut) in [Cut::Before, Cut::After].into_iter().enumerate() {
        let relay = Relay::new(&run, Role::Receive, cut, 1);
        site.run = relay.run();
        deliver(site.service(), &["alice@example.test"], MESSAGE);
        assert_eq!(relay.cuts.load(Ordering::SeqCst), 0);
        site.run.clone_from(&run);
        assert_eq!(total(&site, ALICE), count as u64 + 1);
    }
    // A store that never answers gets a temporary refusal in time.
    let relay = Relay::new(&run, Role::Receive, Cut::Before, usize::MAX);
    site.run = relay.run();
    let reply = send(site.service(), &["alice@example.test"], MESSAGE, None, 1500);
    assert!(reply.starts_with("451 "), "{reply}");
}

#[test]
fn a_method_the_store_fails_leaves_the_answers_of_the_others() {
    let mut site = Site::new();
    deliver(site.service(), &["alice@example.test"], MESSAGE);
    let relay = Relay::with(&site.run, Role::Frontend, |_| None);
    site.run = relay.run();
    let args = json!({"accountId": local(ALICE)});
    let first = json!([["Mailbox/get", args, "0"]]);
    let whole = jmap(&site, first).remove(0);
    let asked = relay.pages.load(Ordering::SeqCst);
    let stopped = |reason| wire_answer(Answer::Aborted { reason, call: 0 });
    let busy = ("serverUnavailable", "storageBusy");
    let limit = ("serverFail", "storageWorkLimit");
    for (answer, (kind, reason)) in [
        (wire_answer(Answer::Busy("queries")), busy),
        (stopped(AbortReason::Handles), limit),
        (stopped(AbortReason::Budget), limit),
    ] {
        *relay.instead.lock().unwrap() = Some((asked, answer));
        let calls = json!([
            ["Mailbox/get", args, "0"],
            ["Email/query", args, "1"],
            ["Core/echo", {"a": 1}, "2"],
        ]);
        let answers = jmap(&site, calls);
        assert!(relay.instead.lock().unwrap().is_none());
        assert_eq!(answers[0]["list"], whole["list"]);
        let error = json!({"type": kind, "description": reason});
        assert_eq!(answers[1], error);
        assert_eq!(answers[2], json!({"a": 1}));
    }
}

fn wire_answer(answer: Answer<'_>) -> Vec<u8> {
    let mut frame = vec![0; 1024];
    let length = answer.encode(&mut frame).unwrap();
    frame.truncate(length);
    frame
}

#[test]
fn a_message_that_comes_while_the_store_restarts_is_stored_once() {
    const MAIL: usize = 60;
    let mut site = Site::new();
    let mut store = std::mem::replace(&mut site.store, Server::create(td_mta_schema::SCHEMA));
    let sent = AtomicU64::new(0);
    std::thread::scope(|scope| {
        let sender = scope.spawn(|| {
            for _ in 0..MAIL {
                // The sender comes again with what was refused for now. Its
                // time is longer than a start may take: a message that was
                // stored while its time ran out would come twice.
                loop {
                    let to = ["alice@example.test"];
                    let reply = send(site.service(), &to, MESSAGE, None, 600_000);
                    if reply.starts_with("250 ") {
                        break;
                    }
                    assert!(reply.starts_with("451 "), "{reply}");
                }
                sent.fetch_add(1, Ordering::SeqCst);
            }
        });
        // Once told to end, and then without having been told, as in a power
        // cut, each time with a message on its way.
        for (after, told) in [(5, true), (20, false), (35, true), (50, false)] {
            while sent.load(Ordering::SeqCst) < after && !sender.is_finished() {
                std::thread::sleep(Duration::from_millis(1));
            }
            if told {
                store.stop();
            } else {
                store.kill();
            }
            std::thread::sleep(Duration::from_millis(200));
            store.start();
        }
        sender.join().unwrap();
        assert_eq!(total(&site, ALICE), MAIL as u64);
    });
}

#[test]
fn a_full_store_takes_no_mail_until_there_is_room_again() {
    let to = ["alice@example.test"];
    let store = Server::sized(td_mta_schema::SCHEMA, "32M", "max-size 32M\n");
    let site = Site::on(td_mta_schema::SCHEMA, store);
    let line = format!("{}\r\n", "x".repeat(76));
    let mail = format!("{MESSAGE}{}", line.repeat((1 << 20) / line.len()));
    let mut taken = 0;
    let refused = loop {
        let reply = send(site.service(), &to, &mail, None, 30_000);
        if !reply.starts_with("250 ") {
            break reply;
        }
        taken += 1;
        assert!(taken < 32);
    };
    assert!(refused.starts_with("451 "), "{refused}");
    assert!(taken > 8, "{taken}");
    // It is still read, and what is deleted makes room.
    let mail_now = changes::emails(&site);
    assert_eq!(mail_now.len(), taken);
    let gone = json!({"destroy": mail_now});
    let gone = changes::set(&site, &site.password, gone);
    assert_eq!(gone["destroyed"].as_array().unwrap().len(), taken, "{gone}");
    let until = Instant::now() + Duration::from_secs(60);
    while !send(site.service(), &to, &mail, None, 30_000).starts_with("250 ") {
        assert!(Instant::now() < until, "no room came back");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn one_request_asks_for_as_many_emails_as_two_methods_may() {
    let site = Site::new();
    deliver(site.service(), &["alice@example.test"], MESSAGE);
    let known = changes::emails(&site).remove(0);
    let ids = |from: u64| {
        let unknown = |id: u64| local(EmailId::from_bytes((u128::from(id) + 1).to_be_bytes()));
        let ids = (from..from + 255).map(unknown).chain([known.clone()]);
        json!({"accountId": local(ALICE), "ids": ids.collect::<Vec<_>>(), "properties": ["subject"]})
    };
    let calls = json!([["Email/get", ids(0), "0"], ["Email/get", ids(255), "1"]]);
    for answer in jmap(&site, calls) {
        assert_eq!(answer["list"][0]["subject"], json!("Lunch"));
        assert_eq!(answer["notFound"].as_array().unwrap().len(), 255);
    }
}

#[test]
fn a_message_of_very_many_short_lines_is_taken() {
    let site = Site::new();
    let mail = format!("{MESSAGE}{}", "\r\n".repeat(4_500_000));
    // The machine may be busy with other tests, and this is not about time.
    let most = Duration::from_secs(300);
    let (began, to) = (Instant::now(), ["alice@example.test"]);
    let reply = send(site.service(), &to, &mail, None, most.as_millis() as u64);
    let took = began.elapsed();
    assert!(
        reply.starts_with("250 "),
        "{reply} after {took:?} of {most:?}"
    );
    assert_eq!(total(&site, ALICE), 1);
}

#[test]
fn a_full_account_or_another_configuration_takes_no_mail() {
    let site = Site::new();
    let to = ["alice@example.test"];
    let mut full = site.service();
    full.quotas.blob_count = 1;
    deliver(full, &to, MESSAGE);
    assert!(send(full, &to, MESSAGE, None, 30_000).starts_with("452 "));
    let mut other = site.service();
    other.selection.generation = 2;
    assert!(send(other, &to, MESSAGE, None, 30_000).starts_with("451 "));
    assert_eq!(total(&site, ALICE), 1);
}

#[test]
fn a_message_for_a_full_account_is_not_uploaded() {
    let site = Site::new();
    let relay = Relay::with(&site.run, Role::Receive, |_| None);
    let through = relay.run();
    let uploads = || relay.uploads.load(Ordering::SeqCst);
    let to = ["alice@example.test"];
    let mut service = site.service();
    service.store.run = &through;
    deliver(service, &to, MESSAGE);
    let before = uploads();
    assert!(before > 0);
    // Only the message itself shows that it is larger than what is left.
    service.quotas.body_bytes = usage(&site)[0] + 10;
    let reply = send(service, &to, MESSAGE, None, 30_000);
    assert!(reply.starts_with("452 "), "{reply}");
    assert_eq!(uploads(), before);
}

#[test]
fn what_became_of_a_change_is_not_asked_where_nothing_can_answer() {
    let mut site = Site::new();
    let run = site.run.clone();
    let relay = Relay::new(&run, Role::Owner, Cut::Before, 1);
    let mut db = connect(&site.mail, &relay.run(), Role::Owner, &site.budget);
    let lost = call(&mut db, "store_install", &[Value::Bytes(&EPOCH)]);
    let Err(Failure::Unknown { pending, .. }) = lost else {
        panic!("{lost:?}");
    };
    drop(db);
    let mut entropy = SystemEntropy::try_new().unwrap();
    let mut settle = |site: &Site| {
        let start = Instant::now();
        let end = start + Duration::from_secs(20);
        let done = site.service().settle(&pending, end, &mut entropy);
        (done, start.elapsed() < Duration::from_secs(10))
    };
    site.run = PathBuf::from("no/absolute/path");
    assert!(matches!(settle(&site), (Err(Stop::Unknown), true)));
    site.run = run;
    assert!(matches!(settle(&site), (Err(Stop::Again), true)));
}

#[test]
fn ids_that_no_email_has_are_not_found() {
    let site = Site::new();
    deliver(site.service(), &["alice@example.test"], MESSAGE);
    let account = local(ALICE);
    let answers = |ids: Json| {
        let get = |name, properties: Json| {
            let args = json!({"accountId": account, "ids": ids, "properties": properties});
            json!([name, args, "0"])
        };
        let calls = json!([
            get("Email/get", json!(["subject"])),
            get("Email/get", json!(["mailboxIds", "keywords", "preview"])),
            get("Thread/get", json!(null)),
            get("Mailbox/get", json!(null)),
        ]);
        jmap(&site, calls)
    };
    let bogus = json!(["bogus", "nothing"]);
    for answer in answers(bogus.clone()) {
        assert_eq!(answer["list"], json!([]), "{answer}");
        assert_eq!(answer["notFound"], bogus, "{answer}");
    }
    for answer in answers(json!([])) {
        assert_eq!(answer["type"], json!(null), "{answer}");
    }
    let mark = json!({"bogus": {"keywords/$seen": true}});
    let none = local(EmailId::from_bytes([8; 16]));
    for (change, refused) in [
        (json!({"destroy": bogus}), "notDestroyed"),
        (json!({"destroy": [none]}), "notDestroyed"),
        (json!({"update": mark}), "notUpdated"),
    ] {
        let answer = changes::set(&site, &site.password, change);
        let refused = answer[refused].as_object().unwrap();
        assert!(!refused.is_empty(), "{answer}");
    }
}

#[test]
fn a_full_account_is_told_of_mail_the_others_received() {
    let site = Site::new();
    let both = ["alice@example.test", "bob@example.test"];
    let mail = format!("{MESSAGE}{}\r\n", "x".repeat(900));
    let mut tight = site.service();
    deliver(tight, &both[..1], &mail);
    // Alice has no room for as much as the notice, which may go over.
    tight.quotas.body_bytes = usage(&site)[0] + 100;
    deliver(tight, &both, &mail);
    assert_eq!((total(&site, ALICE), total(&site, BOB)), (2, 1));
    let account = local(ALICE);
    let (ids, _) = all(&site, EmailScope::All, false, 1);
    let get = json!([["Email/get", {
        "accountId": account,
        "ids": [local(ids[0])],
        "properties": ["subject", "keywords", "textBody", "bodyValues"],
        "fetchTextBodyValues": true
    }, "0"]]);
    let notice = jmap(&site, get).remove(0)["list"][0].clone();
    assert_eq!(notice["subject"], json!("Delivery status report"));
    let part = notice["textBody"][0]["partId"].as_str().unwrap();
    let text = notice["bodyValues"][part]["value"].as_str().unwrap();
    assert!(text.contains("quota is full") && text.contains("carol@sender.test"));
    assert!(!text.contains("bob"));
    // If nobody has room, the sender keeps the message.
    let reply = send(tight, &both[..1], &mail, None, 30_000);
    assert!(reply.starts_with("452 "), "{reply}");
    assert_eq!(total(&site, ALICE), 2);
}

#[test]
fn mail_the_senders_policy_disowns_goes_to_one_junk_folder() {
    let site = Site::new();
    let observed = || Observed {
        spf: spf::Outcome::Fail,
        dkim: dkim::Report {
            signatures: vec![dkim::SignatureResult {
                outcome: dkim::Outcome::Fail,
                domain: Some("sender.test".into()),
                selector: Some("mail".into()),
                algorithm: None,
                key_bits: Some(2048),
            }],
            incomplete: false,
            unavailable: false,
        },
        dmarc: dmarc::Report {
            outcome: dmarc::Outcome::Fail,
            author: Some("sender.test".into()),
            policy_domain: Some("sender.test".into()),
            policy: Some(dmarc::Requested {
                disposition: dmarc::Disposition::Quarantine,
                effective: Some(dmarc::Disposition::Quarantine),
                strict_spf: false,
                strict_dkim: true,
            }),
            aligned: None,
        },
    };
    for _ in 0..2 {
        let to = ["alice@example.test"];
        let reply = send(site.service(), &to, MESSAGE, Some(observed()), 30_000);
        assert!(reply.starts_with("250 "), "{reply}");
    }
    let calls = json!([["Mailbox/get", {"accountId": local(ALICE), "ids": null}, "0"]]);
    let folders = jmap(&site, calls);
    let folders = folders[0]["list"].as_array().unwrap();
    assert_eq!(folders.len(), 2);
    let junk = folders
        .iter()
        .find(|folder| folder["role"] == json!("junk"));
    let junk = junk.unwrap();
    assert_eq!(junk["name"], json!("Junk"));
    assert_eq!(junk["totalEmails"], json!(2));

    let (ids, _) = all(&site, EmailScope::All, true, 10);
    let admission = Alloc::UNLIMITED;
    let results = view(&site, ALICE, |view| {
        view.authentication(&admission, ids[0]).unwrap()
    })
    .unwrap();
    let observed = observed();
    assert_eq!(results.spf, observed.spf);
    assert_eq!(results.spf_domain.as_deref(), Some("sender.test"));
    assert_eq!(results.dkim, observed.dkim);
    assert_eq!(results.dmarc.author, observed.dmarc.author);
    let policy = results.dmarc.policy.unwrap();
    assert_eq!(policy.disposition, dmarc::Disposition::Quarantine);
    assert!(policy.strict_dkim && !policy.strict_spf);
}
