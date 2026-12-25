//! Drafts a device composes, with what it uploaded attached.
use super::{
    blobs::{download, upload, usage},
    changes::{ask, folder, inbox, set},
    *,
};

/// A draft in the Inbox as td-mail describes it, with more properties.
pub(super) fn draft(more: Json) -> Json {
    let mut draft = json!({
        "mailboxIds": {inbox(): true},
        "keywords": {"$draft": true, "$seen": true},
        "from": [{"name": "Alice", "email": "alice@example.test"}],
        "to": [{"email": "carol@sender.test"}],
        "bcc": [{"name": null, "email": "dave@sender.test"}],
        "subject": "Re: Lunch",
        "messageId": ["draft@example.test"],
        "sentAt": "2026-01-02T03:04:05Z",
        "textBody": [{"partId": "text", "type": "text/plain"}],
        "bodyValues": {"text": {"value": "Noon.\n", "isEncodingProblem": false,
            "isTruncated": false}},
    });
    for (key, value) in more.as_object().unwrap() {
        let _ = draft.insert(key.as_str(), value.clone());
    }
    draft
}

fn create(site: &Site, password: &DevicePassword, more: Json) -> Json {
    set(site, password, json!({"create": {"d": draft(more)}}))
}

fn attachment(blob: &str) -> Json {
    json!({"attachments": [{"blobId": blob, "name": "notes.txt", "type": "text/plain",
        "disposition": "attachment"}]})
}

#[test]
fn a_draft_is_kept_with_what_was_attached() {
    let site = Site::new();
    let alice = ["alice@example.test"];
    deliver(site.service(), &alice, MESSAGE);
    let get = |ids: Json, properties: Json| {
        let args = json!({"ids": ids, "properties": properties});
        ask(site.service(), &site.phone, "Email/get", args)
    };
    let first = changes::emails(&site);
    let blob = upload(site.service(), &site.password, b"Bring bread.").unwrap();
    let received = get(json!(first), json!(["threadId"]));
    let mut more = attachment(&blob);
    let reply = json!(["first@sender.test"]);
    let _ = more.insert("inReplyTo", reply);
    let before = received["state"].clone();
    let made = create(&site, &site.password, more);
    assert_eq!(made["oldState"], before);
    let created = &made["created"]["d"];
    let id = created["id"].as_str().unwrap();
    // It belongs to the conversation it answers.
    assert_eq!(created["threadId"], received["list"][0]["threadId"]);
    let properties = json!([
        "blobId",
        "threadId",
        "mailboxIds",
        "keywords",
        "size",
        "subject",
        "to",
        "bcc",
        "messageId",
        "inReplyTo",
        "attachments",
        "preview"
    ]);
    let answer = get(json!([id]), properties);
    assert_eq!(answer["state"], made["newState"]);
    let kept = &answer["list"][0];
    for name in ["blobId", "threadId", "size"] {
        assert_eq!(kept[name], created[name], "{name}");
    }
    assert_eq!(kept["mailboxIds"], json!({inbox(): true}));
    assert_eq!(kept["keywords"], json!({"$draft": true, "$seen": true}));
    assert_eq!(kept["bcc"][0]["email"], json!("dave@sender.test"));
    assert_eq!(kept["messageId"], json!(["draft@example.test"]));
    assert_eq!(kept["preview"], json!("Noon."));
    let part = &kept["attachments"][0];
    assert_eq!(part["name"], json!("notes.txt"));
    // The whole message is the other device's too, unlike the upload.
    let whole = download(&site, &site.phone, kept["blobId"].as_str().unwrap()).unwrap();
    let whole = String::from_utf8(whole).unwrap();
    assert!(whole.contains("QnJpbmcgYnJlYWQu"), "{whole}");
    assert_eq!(download(&site, &site.phone, &blob), Err(Error::NotFound));
    // Another draft may forward the message itself.
    let stored = kept["blobId"].as_str().unwrap();
    let again = create(&site, &site.phone, attachment(stored));
    assert!(again["created"]["d"]["id"].as_str().is_some(), "{again}");
}

#[test]
fn a_draft_that_cannot_be_kept_says_why() {
    let site = Site::new();
    let clean = usage(&site);
    let blob = upload(site.service(), &site.password, b"mine").unwrap();
    let own = usage(&site);
    assert_eq!(own[1], clean[1] + 1);
    let refused = |password, more: Json| {
        let answer = create(&site, password, more);
        assert_eq!(answer["oldState"], answer["newState"]);
        answer["notCreated"]["d"].clone()
    };
    let invalid = |property: &str| json!({"type": "invalidProperties", "properties": [property]});
    // The upload is another device's.
    let other = refused(&site.phone, attachment(&blob));
    assert_eq!(other, invalid("attachments"));
    let nowhere = local(MailboxId::from_bytes([77; 16]));
    let lost = refused(&site.password, json!({"mailboxIds": {nowhere: true}}));
    assert_eq!(lost, invalid("mailboxIds"));
    let state = ask(site.service(), &site.phone, "Email/get", json!({"ids": []}));
    folder(&site, "Work");
    let args = json!({"ifInState": state["state"].clone(), "create": {"d": draft(json!({}))}});
    let stale = set(&site, &site.password, args);
    assert_eq!(stale["type"], json!("stateMismatch"));
    let mut service = site.service();
    service.quotas.body_bytes = own[0] + 10;
    let args = json!({"create": {"d": draft(json!({}))}});
    let full = ask(service, &site.password, "Email/set", args);
    assert_eq!(full["type"], json!("serverUnavailable"));
    // None of them left anything behind.
    assert_eq!(usage(&site), own);
}

#[test]
fn a_draft_whose_answer_is_lost_is_kept_once() {
    let mut site = Site::new();
    let run = site.run.clone();
    for (count, cut) in [Cut::Before, Cut::After].into_iter().enumerate() {
        let relay = Relay::new(&run, Role::Frontend, cut, 1);
        site.run = relay.run();
        let made = create(&site, &site.password, json!({}));
        assert_eq!(relay.cuts.load(Ordering::SeqCst), 0);
        site.run.clone_from(&run);
        let ids = changes::emails(&site);
        assert_eq!(ids.len(), count + 1);
        let id = made["created"]["d"]["id"].as_str().unwrap();
        assert!(ids.iter().any(|kept| kept == id));
        assert_eq!(usage(&site)[1], count as u64 + 1);
    }
}
