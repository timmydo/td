//! Signing in, and hearing of what changed.
use super::{changes::folder, relaying::select, *};
use crate::{
    http_auth::{Authenticator, EventCredential, Principal},
    tddb::SignIn,
};

fn revoke(site: &Site, password: &DevicePassword) {
    let device = Presented::parse(password.expose()).unwrap().id();
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    let args = [
        Value::Bytes(ALICE.as_bytes()),
        Value::Bytes(device.as_bytes()),
        Value::Bytes(&[3; 16]),
        Value::Bytes(&[4; 32]),
        Value::Bytes(&EPOCH),
    ];
    call(&mut db, "device_revoke", &args).unwrap();
}

#[test]
fn a_device_signs_in_to_its_account_until_it_is_revoked() {
    let site = Site::new();
    let clock = RuntimeClock::new();
    let end = || Deadline::after(clock.sample().unwrap().monotonic, 5000).unwrap();
    let accounts = [("alice", ALICE), ("bob", BOB)];
    let sign_in = |name: &str, password: &[u8]| {
        SignIn {
            service: site.service(),
            accounts: &accounts,
            clock: &clock,
        }
        .authenticate(name, password, end())
    };
    let [alices, phone, bobs] = [&site.password, &site.phone, &site.bobs].map(|own| own.expose());
    let device = Presented::parse(alices).unwrap().id();
    let account = ALICE;
    assert_eq!(
        sign_in("alice", alices),
        Ok(Some(Principal { account, device }))
    );
    assert!(sign_in("bob", bobs).unwrap().is_some());
    for (name, password) in [
        ("bob", alices),
        ("alice", bobs),
        ("carol", alices),
        ("alice", b"password"),
        ("alice", &[phone, b"0"].concat()),
    ] {
        assert_eq!(sign_in(name, password), Ok(None), "{name}");
    }
    revoke(&site, &site.password);
    assert_eq!(sign_in("alice", alices), Ok(None));
    assert!(sign_in("alice", phone).unwrap().is_some());
    // It may be right, but this process no longer knows whom it serves.
    let service = site.service();
    select(&site);
    let old = SignIn {
        service,
        accounts: &accounts,
        clock: &clock,
    };
    assert_eq!(old.authenticate("alice", phone, end()), Err(Error::Busy));
}

#[test]
fn a_device_hears_of_changes_until_it_is_revoked() {
    let site = Site::new();
    let clock = RuntimeClock::new();
    let password = site.password.expose();
    let principal = Principal {
        account: ALICE,
        device: Presented::parse(password).unwrap().id(),
    };
    let observe = |principal, credential: EventCredential<&[u8]>| {
        let end = Deadline::after(clock.sample().unwrap().monotonic, 5000).unwrap();
        SignIn {
            service: site.service(),
            accounts: &[("alice", ALICE)],
            clock: &clock,
        }
        .observe_events(principal, credential, end)
    };
    let snapshot = |identity| {
        web(site.service(), password, |api, _, _, _| {
            api.event_snapshot(identity)
        })
    };
    let shown = |identity| snapshot(identity).unwrap();
    let first = observe(principal, EventCredential::Password(password)).unwrap();
    let again = || {
        observe(
            principal,
            EventCredential::Continued(first.credential_stamp),
        )
    };
    assert_eq!(again().unwrap().identity, first.identity);
    let mut before = shown(first.identity);
    deliver(site.service(), &["alice@example.test"], MESSAGE);
    let after = shown(again().unwrap().identity);
    assert_ne!(before, after);
    before = after;
    folder(&site, "Work");
    assert_ne!(before, shown(again().unwrap().identity));

    let others = Principal {
        account: BOB,
        ..principal
    };
    for (principal, credential) in [
        (principal, EventCredential::Password(site.phone.expose())),
        (principal, EventCredential::Continued([0; 32])),
        (others, EventCredential::Password(password)),
    ] {
        let refused = observe(principal, credential).err();
        assert_eq!(refused, Some(Error::Forbidden));
    }
    // Bob's own password does not help where Bob is not served.
    let password = site.bobs.expose();
    let bob = Principal {
        account: BOB,
        device: Presented::parse(password).unwrap().id(),
    };
    let refused = observe(bob, EventCredential::Password(password)).err();
    assert_eq!(refused, Some(Error::Forbidden));
    // What was observed of another account or store is not this one's.
    let (mut account, mut epoch) = (first.identity, first.identity);
    account.account = BOB;
    epoch.epoch = StoreEpoch::from_bytes([8; 16]);
    for other in [account, epoch] {
        assert_eq!(snapshot(other).err(), Some(Error::Forbidden));
    }
    revoke(&site, &site.password);
    assert_eq!(again().err(), Some(Error::Forbidden));
}
