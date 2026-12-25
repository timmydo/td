//! The mail service against a real, fresh store.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::{MailSchema, RoleSocket};
use crate::ports::Error;
use std::{
    path::Path,
    time::{Duration, Instant},
};
use td_alloc::Budget;
use td_crypto::{Crypto, Digest, Provider, SystemEntropy};
use td_db_client::{client, wire::Arg, wire::CallIn};
use td_db_types::Value;
use td_mta_schema::write::{Failure, Role, Writer};

mod store_server;
use store_server::Store;

const EPOCH: [u8; 16] = [7; 16];

fn budget() -> Budget {
    Budget::new(512 << 20).unwrap()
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

#[test]
fn the_schema_and_its_digest_cover_the_same_bytes() {
    let budget = budget();
    let mail = MailSchema::load(&budget).unwrap();
    assert_eq!(mail.schema().store(), "mail");
    for role in [Role::Frontend, Role::Receive, Role::Relay, Role::Owner] {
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
    let mut store = Store::create();
    store.start();
    let install = |role| {
        let mut db = connect(&mail, &store.run(), role, &budget);
        call(&mut db, "store_install", &[Value::Bytes(&EPOCH)])
    };
    for role in [Role::Frontend, Role::Receive, Role::Relay] {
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
    assert!(other.is_err());
}
