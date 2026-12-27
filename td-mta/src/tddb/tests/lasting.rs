//! A server after years at work. What it counts and keeps grows with every
//! message, so whatever is held to a number here is held to a very low one.
use super::{
    blobs::{download, upload as attach},
    changes::{ask, emails, set, TO},
    relaying::{drain, message, reports, select, until, Closed, Process, FLOOR},
    sending::{drafted, hand_in, states},
    *,
};
use crate::{
    route_health::Failure,
    tddb::relay::{attempt::Smarthost, Turn},
    tls_policy::tests::smart_host::{polite, Heard, SmartHost},
};

/// Four of whatever may be a thousand, or a few hundred, at a time.
fn low() -> String {
    td_mta_schema::SCHEMA
        .replace("< 1024", "< 4")
        .replace("active < 256", "active < 4")
}

/// The same, and what is kept for 30 days is kept for none.
fn brief() -> &'static str {
    let mut schema = low();
    for (from, to) in [
        ("< now() - 2592000000", "<= now()"),
        (
            "update submissions set completed_at = $at,",
            "update submissions set completed_at = $at - 2592000000,",
        ),
    ] {
        assert!(schema.contains(from), "{from}");
        schema = schema.replace(from, to);
    }
    schema.leak()
}

/// What the relay of the configuration selected now does with `host` until
/// `id` is in one of `end`, for a minute at most, and what it could not do.
fn work<H: Smarthost>(
    site: &Site,
    process: &Process,
    host: &mut H,
    id: &str,
    end: [u64; 2],
) -> Vec<Error> {
    let mut refused = Vec::new();
    let until = Instant::now() + Duration::from_secs(60);
    let relay = process.relay(site.service());
    while states(site, id) != end && Instant::now() < until {
        match relay.step(host) {
            Ok(Turn::Done) => {}
            Ok(_) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => refused.push(error),
        }
    }
    refused
}

/// A device that is made and revoked again.
fn device(site: &Site) {
    use Value::{Bytes, Text, Time};
    let mut entropy = SystemEntropy::try_new().unwrap();
    let (new, _) = device_credentials::generate(ALICE, &mut entropy).unwrap();
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    let [account, id] = [ALICE.as_bytes(), new.id.as_bytes()].map(|id| Bytes(id));
    let create = [
        account,
        id,
        Bytes(&new.salt),
        Bytes(&new.verifier),
        Text("phone"),
        Time(0),
        Bytes(&EPOCH),
    ];
    call(&mut db, "device_create", &create).unwrap();
    call(&mut db, "device_revoke", &[account, id, Bytes(&EPOCH)]).unwrap();
}

/// An upload that no message uses in time.
fn upload(site: &Site, limits: &crate::limits::Limits) {
    let clock = RuntimeClock::new();
    let device = Presented::parse(site.password.expose()).unwrap();
    let end = Instant::now() + Duration::from_secs(300);
    let entropy = SystemEntropy::try_new().unwrap();
    let service = site.service();
    let changes = service.changes(ALICE, &device, &clock, limits, end, entropy);
    let kept = changes.unwrap().upload(&[7; 4000], 1).unwrap();
    assert!(kept.is_some());
}

#[test]
fn what_is_over_leaves_nothing_in_the_store() {
    let site = Site::with(brief());
    let process = Process::new(1);
    let limits = crate::limits::Limits::default();
    let mut entropy = SystemEntropy::try_new().unwrap();
    let mut after = Vec::new();
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &polite);
        for round in 0..9 {
            deliver(site.service(), TO, MESSAGE);
            message(&site);
            device(&site);
            upload(&site, &limits);
            let made = json!({"create": {"f": {"name": "For a day"}}});
            let made = ask(site.service(), &site.phone, "Mailbox/set", made);
            let folder = made["created"]["f"]["id"].clone();
            let gone = json!({ "destroy": [folder] });
            let gone = ask(site.service(), &site.phone, "Mailbox/set", gone);
            assert_eq!(gone["destroyed"].as_array().unwrap().len(), 1, "{gone}");

            let relay = process.relay(site.service());
            drain(&relay, &mut host);
            let gone = set(&site, &site.phone, json!({"destroy": emails(&site)}));
            assert_eq!(gone["notDestroyed"], json!(null), "{round}");
            std::thread::sleep(Duration::from_millis(20));
            while relay.retain().unwrap() == Turn::Done {}
            let job = Instant::now() + Duration::from_secs(60);
            while site.service().forget_next(4, 0, job, &mut entropy).unwrap() {}
            after.push(site.store.rows());
        }
        assert_eq!(host.taken().len(), 9);
    });
    // The first round leaves what there is one of, or a few.
    assert_eq!(after[2], after[8], "{after:?}");
}

#[test]
fn nothing_that_is_counted_refuses_or_repeats_a_message() {
    let site = Site::with(brief());
    let process = Process::new(1);
    let mut held = Vec::new();
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &polite);
        for round in 1..=12 {
            let mut service = site.service();
            service.quotas.queue_submissions = 2;
            let sent = hand_in(
                service,
                &site.password,
                &drafted(&site, json!({})),
                json!({}),
            );
            let id = sent["created"]["s"]["id"].as_str();
            let id = id.unwrap_or_else(|| panic!("{round}: {sent}"));
            // The smart host is not reached, then refuses the password until
            // it is set again, then takes the message.
            let mut refused = work(&site, &process, &mut Closed(Failure::Network), id, [3, 3]);
            std::thread::sleep(FLOOR);
            let relay = process.relay(site.service());
            for _ in 0..60 {
                match relay.step(&mut Closed(Failure::Auth)) {
                    Ok(Turn::Done) => break,
                    Ok(_) => std::thread::sleep(Duration::from_millis(50)),
                    Err(error) => refused.push(error),
                }
            }
            select(&site);
            refused.extend(work(&site, &process, &mut host, id, [4, 4]));
            let taken = host.taken().len();
            assert_eq!((taken, &refused[..]), (round, &[][..]), "{round}");
            let relay = process.relay(site.service());
            for _ in 0..20 {
                if relay.retain() == Ok(Turn::Idle) {
                    break;
                }
            }
            let gone = set(&site, &site.phone, json!({"destroy": emails(&site)}));
            assert_eq!(gone["notDestroyed"], json!(null), "{round}");
            held.push(holdings(&site));
        }
    });
    assert_eq!(held[1], held[11], "{held:?}");
}

/// Moves all that the store has dated a year back, as if its clock had
/// jumped a year ahead.
const A_YEAR: &str = "
command a_year_passes(account bytes(16)) for owner {
    let sent = select id from submissions where account = $account limit 100;
    for x in sent {
        update submissions set send_at = send_at - 31536000000,
                expires_at = expires_at - 31536000000,
                completed_at = completed_at - 31536000000
            where account = $account and id = x.id;
    }
    let tried = select attempt_id from submission_attempts
        where account = $account limit 100;
    for x in tried {
        update submission_attempts set prepared_at = prepared_at - 31536000000
            where account = $account and attempt_id = x.attempt_id;
    }
    let kept = select blob_id from leases where account = $account limit 100;
    for x in kept {
        update leases set expires_at = expires_at - 31536000000
            where account = $account and blob_id = x.blob_id;
    }
}
";

#[test]
fn a_clock_that_jumps_ahead_removes_nothing_that_can_be_seen() {
    let site = Site::with([td_mta_schema::SCHEMA, A_YEAR].concat().leak());
    let process = Process::new(1);
    let refusing = |heard: Heard<'_>| match heard {
        Heard::Message(_) => Some("554 not this".to_owned()),
        heard => polite(heard),
    };
    // Every email with its folders, its keywords and its whole text.
    let shown = |ids: &[String]| {
        let args = json!({"ids": ids, "properties": ["blobId", "mailboxIds", "keywords"]});
        let found = ask(site.service(), &site.phone, "Email/get", args);
        let list = found["list"].as_array().unwrap();
        let texts: Vec<_> = list
            .iter()
            .map(|email| download(&site, &site.phone, email["blobId"].as_str().unwrap()).unwrap())
            .collect();
        (found["list"].clone(), texts)
    };
    let known = |id: &str| {
        let args = json!({"ids": [id], "properties": ["id"]});
        let found = ask(site.service(), &site.phone, "EmailSubmission/get", args);
        found["list"].as_array().unwrap().len()
    };
    std::thread::scope(|scope| {
        let mut polite_host = SmartHost::new(scope, &polite);
        let mut refusing_host = SmartHost::new(scope, &refusing);
        let relay = process.relay(site.service());
        deliver(site.service(), TO, MESSAGE);
        let blob = attach(site.service(), &site.password, b"Bring bread.").unwrap();
        let file = json!({"attachments": [{"blobId": blob, "name": "notes.txt",
            "type": "text/plain", "disposition": "attachment"}]});
        drafted(&site, file);
        let sent = message(&site);
        until(&site, &relay, &mut polite_host, &sent, |now| now == [4, 4]);
        let failed = message(&site);
        until(&site, &relay, &mut refusing_host, &failed, |now| {
            now == [5, 5]
        });
        let waiting = message(&site);
        let ids = emails(&site);
        let before = shown(&ids);
        assert_eq!((ids.len(), reports(&site).len()), (5, 0));

        let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
        call(&mut db, "a_year_passes", &[Value::Bytes(ALICE.as_bytes())]).unwrap();
        while relay.retain().unwrap() == Turn::Done {}
        // Only that a message was sent, and the upload the draft has copied.
        assert_eq!([&sent, &failed, &waiting].map(|id| known(id)), [0, 1, 1]);
        assert_eq!(download(&site, &site.password, &blob), Err(Error::NotFound));
        assert!(shown(&ids) == before);
        // The report still comes, once. What waits is not sent so late, and
        // not given up either while the network does not confirm the time.
        drain(&relay, &mut polite_host);
        assert_eq!(states(&site, &waiting), [1, 1]);
        while relay.retain().unwrap() == Turn::Done {}
        assert_eq!(reports(&site).len(), 1);
        assert!(shown(&ids) == before);
    });
}
