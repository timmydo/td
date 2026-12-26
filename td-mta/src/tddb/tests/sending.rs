//! Messages handed in to be sent, and what the queue then holds of them.
use super::{
    blobs::download,
    changes::{ask, emails, folder, inbox, set},
    drafts::draft,
    *,
};
use crate::ids::{BlobId, SubmissionId};

/// What the queue holds of a submission.
#[derive(Debug, PartialEq)]
struct Queued {
    from: String,
    to: Vec<String>,
    body: String,
}

pub(super) fn both(submission: &str) -> [[u8; 16]; 2] {
    let id = wire::Id::parse(submission).unwrap().local::<SubmissionId>();
    [*ALICE.as_bytes(), *id.unwrap().as_bytes()]
}

/// The address and the state of each recipient, in order.
pub(super) fn recipients(site: &Site, submission: &str) -> Vec<(String, u64)> {
    let ids = both(submission);
    let args = [&ids[0], &ids[1]].map(|id| Arg::Value(Value::Bytes(id)));
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    td_mta_schema::snapshot::service(&mut db, 5000, &site.epoch, |db| {
        let mut found = Vec::new();
        td_mta_schema::snapshot::rows(db, "cancel_recipients", &args, |row| {
            assert_eq!(row.get(0), Some(Value::Uint(found.len() as u64)));
            match (row.get(1), row.get(2)) {
                (Some(Value::Text(address)), Some(Value::Uint(state))) => {
                    found.push((address.to_owned(), state));
                }
                other => panic!("{other:?}"),
            }
            Ok(())
        })?;
        Ok(found)
    })
    .unwrap()
}

fn queued(site: &Site, submission: &str) -> Queued {
    let ids = both(submission);
    let args = [&ids[0], &ids[1]].map(|id| Arg::Value(Value::Bytes(id)));
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    let (blob, from, count) = td_mta_schema::snapshot::service(&mut db, 5000, &site.epoch, |db| {
        td_mta_schema::snapshot::singleton(db, "cancel_submission", &args, |row| {
            match (row.get(3), row.get(4), row.get(7), row.get(12), row.get(13)) {
                (
                    Some(Value::Bytes(blob)),
                    Some(Value::Text(from)),
                    Some(Value::Uint(count)),
                    Some(Value::Text("smarthost")),
                    Some(Value::Bytes(to)),
                ) if to == crate::tddb::service::DESTINATION => {
                    Ok((blob.to_vec(), from.to_owned(), count))
                }
                other => panic!("{other:?}"),
            }
        })
    })
    .unwrap()
    .unwrap();
    let recipients = recipients(site, submission);
    assert_eq!(count, recipients.len() as u64);
    assert!(recipients.iter().all(|(_, state)| *state == 1));
    let blob = local(BlobId::from_bytes(blob.try_into().unwrap()));
    let body = download(site, &site.phone, &blob).unwrap();
    Queued {
        from,
        to: recipients.into_iter().map(|(address, _)| address).collect(),
        body: String::from_utf8(body).unwrap(),
    }
}

/// The submissions and the bytes of them that Alice's queue holds.
pub(super) fn queue(site: &Site) -> [u64; 2] {
    let [_, _, _, bytes, count] = holdings(site);
    [count, bytes]
}

fn send_args(email: &str, more: Json) -> Json {
    let mut args = json!({"create": {"s": {"emailId": email, "identityId": local(IDENTITY)}}});
    for (key, value) in more.as_object().unwrap() {
        let _ = args.insert(key.as_str(), value.clone());
    }
    args
}

pub(super) fn hand_in(
    service: Service<'_>,
    password: &DevicePassword,
    email: &str,
    more: Json,
) -> Json {
    ask(
        service,
        password,
        "EmailSubmission/set",
        send_args(email, more),
    )
}

/// Alice's new draft.
pub(super) fn drafted(site: &Site, more: Json) -> String {
    let made = set(site, &site.password, json!({"create": {"d": draft(more)}}));
    made["created"]["d"]["id"].as_str().unwrap().to_owned()
}

#[test]
fn a_draft_is_sent_and_filed() {
    let site = Site::new();
    let sent = folder(&site, "Sent");
    let account = local(ALICE);
    let filing = json!({"onSuccessUpdateEmail": {"#s": {
        "keywords/$draft": null,
        format!("mailboxIds/{sent}"): true,
        format!("mailboxIds/{}", inbox()): null,
    }}, "accountId": account});
    let answers = jmap(
        &site,
        json!([
            ["Email/set", {"accountId": account, "create": {"d": draft(json!({}))}}, "0"],
            ["EmailSubmission/set", send_args("#d", filing.clone()), "1"],
        ]),
    );
    let [made, submitted, filed] = answers.as_slice() else {
        panic!("{answers:?}");
    };
    let email = made["created"]["d"]["id"].as_str().unwrap();
    let id = submitted["created"]["s"]["id"].as_str().unwrap();
    assert_eq!(filed["updated"], json!({email: null}));
    let get = |properties| {
        let args = json!({"ids": [email], "properties": properties});
        ask(site.service(), &site.phone, "Email/get", args)
    };
    let kept = get(json!(["blobId", "mailboxIds", "keywords"]));
    assert_eq!(kept["state"], filed["newState"]);
    let kept = &kept["list"][0];
    assert_eq!(kept["mailboxIds"], json!({sent.as_str(): true}));
    assert_eq!(kept["keywords"], json!({"$seen": true}));

    let queued = queued(&site, id);
    assert_eq!(queued.from, "alice@example.test");
    assert_eq!(queued.to, ["carol@sender.test", "dave@sender.test"]);
    // Nobody is told of Dave, but Alice's own copy says so.
    assert!(!queued.body.contains("dave"), "{}", queued.body);
    let own = download(&site, &site.phone, kept["blobId"].as_str().unwrap()).unwrap();
    assert!(String::from_utf8(own).unwrap().contains("dave"));
    assert_eq!(queue(&site), [1, queued.body.len() as u64]);

    // Where it is filed does not undo that it was sent.
    let answers = jmap(
        &site,
        json!([["EmailSubmission/set", send_args(email, filing), "0"]]),
    );
    assert!(answers[0]["created"]["s"]["id"].as_str().is_some());
    let invalid = json!({"type": "invalidProperties", "properties": ["mailboxIds"]});
    assert_eq!(answers[1]["notUpdated"], json!({email: invalid}));
    assert_eq!(queue(&site)[0], 2);
}

#[test]
fn an_unread_draft_counts_as_unread_once_sent() {
    let site = Site::new();
    let email = drafted(&site, json!({}));
    let unseen = json!({"update": {email.as_str(): {"keywords/$seen": null}}});
    let marked = set(&site, &site.password, unseen);
    assert_eq!(marked["updated"], json!({email.as_str(): null}));
    let ask = |method, args| ask(site.service(), &site.phone, method, args);
    let before = ask("Mailbox/get", json!({"ids": [inbox()]}));
    assert_eq!(before["list"][0]["unreadEmails"], json!(0));
    let filing = json!({"accountId": local(ALICE),
        "onSuccessUpdateEmail": {"#s": {"keywords/$draft": null}}});
    let args = json!([["EmailSubmission/set", send_args(&email, filing), "0"]]);
    let answers = jmap(&site, args);
    assert_eq!(answers[1]["updated"], json!({email.as_str(): null}));
    let after = ask("Mailbox/get", json!({"ids": [inbox()]}));
    assert_eq!(after["list"][0]["unreadEmails"], json!(1));
    let since = json!({"sinceState": before["state"]});
    let changed = ask("Mailbox/changes", since);
    assert_eq!(changed["updated"], json!([inbox()]));
}

#[test]
fn a_message_that_cannot_be_sent_says_why() {
    let site = Site::new();
    let email = drafted(&site, json!({}));
    let refused = |email: &str, more: Json| {
        let answer = hand_in(site.service(), &site.password, email, more);
        assert_eq!(answer["oldState"], answer["newState"], "{answer}");
        answer["notCreated"]["s"].clone()
    };
    let kind = |kind: &str| json!({"type": kind});
    let invalid = |property: &str| json!({"type": "invalidProperties", "properties": [property]});
    let nobody = local(EmailId::from_bytes([77; 16]));
    assert_eq!(refused(&nobody, json!({})), invalid("emailId"));
    let other = json!({"create": {"s": {"emailId": email,
        "identityId": local(IdentityId::from_bytes([77; 16]))}}});
    assert_eq!(refused(&email, other), invalid("identityId"));
    let received = |mail: &str| {
        let before = emails(&site);
        deliver(site.service(), &["alice@example.test"], mail);
        let mut new = emails(&site).into_iter();
        new.find(|email| !before.contains(email)).unwrap()
    };
    let bobs = received("From: bob@example.test\r\nTo: carol@sender.test\r\n\r\nHi.\r\n");
    assert_eq!(refused(&bobs, json!({})), kind("forbiddenFrom"));
    let alone = received("From: alice@example.test\r\nSubject: Hi\r\n\r\nHi.\r\n");
    assert_eq!(refused(&alone, json!({})), kind("noRecipients"));

    let state = |method: &str| {
        let args = json!({"ids": [], "properties": ["id"]});
        ask(site.service(), &site.phone, method, args)["state"].clone()
    };
    let old = state("Email/get");
    folder(&site, "Work");
    let stale = hand_in(
        site.service(),
        &site.password,
        &email,
        json!({"ifInState": old}),
    );
    assert_eq!(stale["type"], json!("stateMismatch"));
    let mut service = site.service();
    service.quotas.queue_submissions = 0;
    let full = hand_in(service, &site.password, &email, json!({}));
    assert_eq!(full["notCreated"]["s"], kind("overQuota"));
    assert_eq!(queue(&site), [0, 0]);
}

#[test]
fn a_message_goes_to_as_many_recipients_as_allowed() {
    let site = Site::new();
    let message = |count: usize| {
        let to = (0..count).map(|number| format!("friend{number}@sender.test"));
        let to = to.collect::<Vec<_>>();
        let head = "From: alice@example.test\r\nSubject: All\r\nTo: ";
        let mail = format!("{head}{}\r\n\r\nHello.\r\n", to.join(",\r\n "));
        deliver(site.service(), &["alice@example.test"], &mail);
        (to, emails(&site))
    };
    let (to, one) = message(1000);
    let sent = hand_in(site.service(), &site.password, &one[0], json!({}));
    let id = sent["created"]["s"]["id"].as_str().unwrap();
    assert_eq!(queued(&site, id).to, to);
    let (_, both) = message(1001);
    let new = both.iter().find(|email| **email != one[0]).unwrap();
    let refused = hand_in(site.service(), &site.password, new, json!({}));
    assert_eq!(
        refused["notCreated"]["s"],
        json!({"type": "tooManyRecipients", "maxRecipients": 1000})
    );
}

#[test]
fn a_message_whose_answer_is_lost_is_sent_once() {
    let mut site = Site::new();
    let email = drafted(&site, json!({}));
    let run = site.run.clone();
    for (count, cut) in [Cut::Before, Cut::After].into_iter().enumerate() {
        let relay = Relay::new(&run, Role::Frontend, cut, 1);
        site.run = relay.run();
        let sent = hand_in(site.service(), &site.password, &email, json!({}));
        assert_eq!(relay.cuts.load(Ordering::SeqCst), 0);
        site.run.clone_from(&run);
        assert_eq!(queue(&site)[0], count as u64 + 1);
        let id = sent["created"]["s"]["id"].as_str().unwrap();
        assert_eq!(queued(&site, id).to.len(), 2);
    }
}

#[test]
fn what_was_sent_is_listed_by_time() {
    let site = Site::new();
    let identities = ask(
        site.service(),
        &site.phone,
        "Identity/get",
        json!({"ids": null}),
    );
    let identity = &identities["list"][0];
    assert_eq!(identity["id"], json!(local(IDENTITY)));
    assert_eq!(identity["email"], json!("alice@example.test"));
    let email = drafted(&site, json!({}));
    let send = |_| {
        // Two of one millisecond would be listed by id.
        std::thread::sleep(Duration::from_millis(3));
        let sent = hand_in(site.service(), &site.password, &email, json!({}));
        sent["created"]["s"]["id"].as_str().unwrap().to_owned()
    };
    let sent: Vec<String> = (0..5).map(send).collect();
    let query = |identity, (after, before), more: Json| {
        let mut args = json!({"filter": {"identityIds": [local(identity)],
            "after": after, "before": before}, "calculateTotal": true});
        for (key, value) in more.as_object().unwrap() {
            let _ = args.insert(key.as_str(), value.clone());
        }
        ask(site.service(), &site.phone, "EmailSubmission/query", args)
    };
    let always = ("2020-01-01T00:00:00Z", "2100-01-01T00:00:00Z");
    let ids = |answer: &Json| {
        let ids = answer["ids"].as_array().unwrap().iter();
        ids.map(|id| id.as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let sorted =
        |ascending: bool| json!({"sort": [{"property": "sendAt", "isAscending": ascending}]});
    for ascending in [true, false] {
        let whole = query(IDENTITY, always, sorted(ascending));
        assert_eq!(whole["total"], json!(5));
        let mut order = sent.clone();
        if !ascending {
            order.reverse();
        }
        assert_eq!(ids(&whole), order);
        let mut pages = Vec::new();
        for position in [0, 2, 4] {
            let mut page = sorted(ascending);
            let _ = page.insert("position", json!(position));
            let _ = page.insert("limit", json!(2));
            pages.extend(ids(&query(IDENTITY, always, page)));
        }
        assert_eq!(pages, order);
    }
    let long_ago = ("2020-01-01T00:00:00Z", "2021-01-01T00:00:00Z");
    assert_eq!(query(IDENTITY, long_ago, json!({}))["total"], json!(0));
    let other = IdentityId::from_bytes([77; 16]);
    assert_eq!(query(other, always, json!({}))["ids"], json!([]));

    // It outlives the message it was made from.
    set(&site, &site.password, json!({"destroy": [email]}));
    let nothing = local(SubmissionId::from_bytes([77; 16]));
    let args = json!({"ids": [sent[0], nothing], "properties": ["id", "emailId"]});
    let found = ask(site.service(), &site.phone, "EmailSubmission/get", args);
    assert_eq!(found["list"], json!([{"id": sent[0], "emailId": email}]));
    assert_eq!(found["notFound"], json!([nothing]));
}

pub(super) fn cancel(service: Service<'_>, password: &DevicePassword, submission: &str) -> Json {
    let args = json!({"update": {submission: {"undoStatus": "canceled"}}});
    ask(service, password, "EmailSubmission/set", args)
}

/// Every recipient's state.
pub(super) fn states(site: &Site, submission: &str) -> Vec<u64> {
    recipients(site, submission)
        .into_iter()
        .map(|(_, state)| state)
        .collect()
}

#[test]
fn a_message_is_taken_back_for_all_its_recipients() {
    let site = Site::new();
    let to = (0..600).map(|number| format!("friend{number}@sender.test"));
    let to = to.collect::<Vec<_>>().join(",\r\n ");
    let mail = format!("From: alice@example.test\r\nTo: {to}\r\n\r\nHello.\r\n");
    deliver(site.service(), &["alice@example.test"], &mail);
    let email = emails(&site).remove(0);
    let sent = hand_in(site.service(), &site.password, &email, json!({}));
    let id = sent["created"]["s"]["id"].as_str().unwrap();
    // The other device may do it.
    let done = cancel(site.service(), &site.phone, id);
    assert_eq!(done["updated"], json!({id: null}));
    assert_eq!(done["oldState"], sent["newState"]);
    assert_ne!(done["newState"], done["oldState"]);
    assert_eq!(states(&site, id), [6; 600]);
    // It waits no more, so it leaves room in the queue.
    assert_eq!(queue(&site), [0, 0]);
    // To do it again changes nothing.
    let again = cancel(site.service(), &site.password, id);
    assert_eq!(again["updated"], json!({id: null}));
    assert_eq!(again["oldState"], done["newState"]);
    assert_eq!(again["newState"], done["newState"]);
    let nothing = local(SubmissionId::from_bytes([77; 16]));
    let missing = cancel(site.service(), &site.password, &nothing);
    assert_eq!(
        missing["notUpdated"],
        json!({nothing: {"type": "notFound"}})
    );
}

#[test]
fn a_cancellation_whose_answer_is_lost_is_made_once() {
    let mut site = Site::new();
    let email = drafted(&site, json!({}));
    let run = site.run.clone();
    for cut in [Cut::Before, Cut::After] {
        let sent = hand_in(site.service(), &site.password, &email, json!({}));
        let id = sent["created"]["s"]["id"].as_str().unwrap();
        let relay = Relay::new(&run, Role::Frontend, cut, 1);
        site.run = relay.run();
        let done = cancel(site.service(), &site.password, id);
        assert_eq!(relay.cuts.load(Ordering::SeqCst), 0);
        site.run.clone_from(&run);
        assert_eq!(done["updated"], json!({id: null}));
        let again = cancel(site.service(), &site.password, id);
        assert_eq!(again["newState"], done["newState"]);
    }
}
