//! Searching the text of messages, with and without the index.
use super::{
    super::Pass,
    changes::{ask, emails, folder, inbox, set, TO},
    relaying::{select, Stop},
    *,
};
use crate::{ids::SubmissionId, smtp_receiving::Control, storage::SubmissionQuery};
use td_mta_schema::snapshot;

/// Fill the index, and say what the pass did.
fn index(site: &Site) -> (u64, u64) {
    let mut entropy = SystemEntropy::try_new().unwrap();
    let job = Instant::now() + Duration::from_secs(300);
    let mut pass = Pass::default();
    while site
        .service()
        .index_next(&mut pass, job, &mut entropy)
        .unwrap()
    {}
    (pass.added, pass.skipped)
}

/// Add every text to the index as the upkeep does: a store that takes too
/// long, or does not say what became of a step, ends that step and not the
/// work, and the next pass finds what is left.
fn index_all(site: &Site) {
    let mut entropy = SystemEntropy::try_new().unwrap();
    let job = Instant::now() + Duration::from_secs(300);
    let (mut pass, mut late) = (Pass::default(), false);
    loop {
        match site.service().index_next(&mut pass, job, &mut entropy) {
            Ok(true) => {}
            Ok(false) if late => (pass, late) = (Pass::default(), false),
            Ok(false) => return,
            Err(Error::Deadline | Error::Busy) if Instant::now() < job => {
                late = true;
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => panic!("{error:?}"),
        }
    }
}

/// It reads the mail of strangers, so whoever takes it over with a message
/// must find nothing else in the store and change none of it.
#[test]
fn the_index_is_refused_what_it_does_not_need() {
    let site = Site::new();
    deliver(site.service(), &["alice@example.test"], MESSAGE);
    let run = site.store.run();
    let connect = || connect(&site.mail, &run, Role::Upkeep, &site.budget);
    let denied = client::Error::Refused(client::Refusal::Denied);
    let (id, text) = (Value::Bytes(&[7; 16]), Value::Text("mail"));
    for (query, args) in [
        ("device_credential", [id, id].as_slice()),
        ("device_list", &[id, id]),
        ("config_version", &[id]),
        ("material", &[id]),
        ("service_material", &[id]),
        ("service_certificate", &[text]),
        ("blob_read", &[id, id]),
        ("queue_oldest", &[id]),
        ("services", &[]),
    ] {
        let args: Vec<_> = args.iter().copied().map(Arg::Value).collect();
        let read = snapshot::service(&mut connect(), 5000, &EPOCH, |db| {
            snapshot::rows(db, query, &args, |_| Ok(()))
        });
        assert_eq!(read, Err(snapshot::Error::Client(denied)), "{query}");
    }
    for (command, args) in [
        ("maintenance_enter", [Value::Bytes(&EPOCH)].as_slice()),
        ("acme_forget", &[text, Value::Bytes(&EPOCH)]),
        ("materials_prune", &[Value::Bytes(&EPOCH)]),
        ("log_sweep", &[]),
    ] {
        let refused = call(&mut connect(), command, args);
        assert_eq!(refused, Err(Failure::Client(denied)), "{command}");
    }
    assert_eq!(index(&site), (1, 0));
}

#[test]
fn the_index_keeps_no_upload_while_it_waits_long_for_another() {
    let site = Site::new();
    deliver(site.service(), &["alice@example.test"], MESSAGE);
    let run = site.store.run();
    let others: Vec<_> = (0..3u8)
        .map(|n| {
            let mut db = connect(&site.mail, &run, Role::Upkeep, &site.budget);
            db.blob_begin(1, &[n; 32], 300_000).unwrap();
            db
        })
        .collect();
    // It gets the last place for the fields and none for the other text.
    let mut entropy = SystemEntropy::try_new().unwrap();
    let began = Instant::now();
    let job = began + Duration::from_secs(300);
    let found = site
        .service()
        .index_next(&mut Pass::default(), job, &mut entropy);
    assert_eq!(found, Err(Error::Busy));
    assert!(began.elapsed() < Duration::from_secs(200));
    drop(others);
    assert_eq!(index(&site), (1, 0));
}

/// Alice's emails that `filter` finds, by their place in `mail`.
fn find(site: &Site, mail: &[String], filter: Json) -> Vec<usize> {
    let args = json!({"filter": filter, "calculateTotal": true});
    let answer = ask(site.service(), &site.phone, "Email/query", args);
    let ids = answer["ids"].as_array().unwrap();
    assert_eq!(answer["total"], json!(ids.len()), "{answer}");
    let mut found: Vec<_> = ids
        .iter()
        .map(|id| mail.iter().position(|email| id == &json!(email)).unwrap())
        .collect();
    found.sort_unstable();
    found
}

#[test]
fn each_text_is_added_to_the_index_once() {
    let site = Site::new();
    assert_eq!(index(&site), (0, 0));
    for _ in 0..3 {
        deliver(site.service(), TO, MESSAGE);
    }
    assert_eq!(index(&site), (3, 0));
    assert_eq!(index(&site), (0, 0));
    deliver(site.service(), TO, MESSAGE);
    let gone = json!({"destroy": [&emails(&site)[3]]});
    deliver(site.service(), TO, MESSAGE);
    set(&site, &site.password, gone);
    assert_eq!(index(&site), (1, 0));
}

#[test]
fn the_index_does_not_read_on_behind_the_next_text() {
    // The store looks at four texts for one answer, not at 4,096.
    let few = (
        "search_prepare_blobs",
        "limit 17 scan 4096",
        "limit 17 scan 4",
    );
    let mut site = Site::with(limited(&[few]));
    let relay = Relay::with(&site.run, Role::Upkeep, |_| None);
    let asked = |site: &Site| {
        let mut entropy = SystemEntropy::try_new().unwrap();
        let job = Instant::now() + Duration::from_secs(300);
        let before = relay.pages.load(Ordering::SeqCst);
        let mut pass = Pass::default();
        let found = site.service().index_next(&mut pass, job, &mut entropy);
        assert_eq!(found, Ok(true));
        relay.pages.load(Ordering::SeqCst) - before
    };
    let pages = [4, 36].map(|mail| {
        // The relay leads to one role's socket only.
        site.run = site.store.run();
        for _ in 0..mail {
            deliver(site.service(), TO, MESSAGE);
        }
        site.run = relay.run();
        asked(&site)
    });
    assert_eq!(pages[0], pages[1]);
}

#[test]
fn text_is_found_in_what_messages_say() {
    let site = Site::new();
    let lunch = "From: carol@sender.test\r\nSubject: Lunch\r\n\r\nAt the harbour, twelve.\r\n";
    let encoded = "From: dave@sender.test\r\nSubject: =?utf-8?q?Caf=C3=A9?=\r\n\
        MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\
        Content-Transfer-Encoding: base64\r\n\r\nVHdlbHZlIGNoYWlycw==\r\n";
    for mail in [lunch, encoded, MESSAGE] {
        deliver(site.service(), TO, mail);
    }
    let mail = emails(&site);
    let friends = folder(&site, "Friends");
    let to = json!({"mailboxIds": {friends.as_str(): true}});
    set(&site, &site.password, json!({"update": {&mail[1]: to}}));
    let text = |text: &str| find(&site, &mail, json!({"text": text}));
    let within = |folder: &str, text: &str| {
        let conditions = json!([{"inMailbox": folder}, {"text": text}]);
        let filter = json!({"operator": "AND", "conditions": conditions});
        find(&site, &mail, filter)
    };
    let all = || {
        assert_eq!(text("twelve"), [0, 1]);
        assert_eq!(text("HARBOUR"), [0]);
        assert_eq!(text("harbour lunch"), [0]);
        assert_eq!(text("lunch"), [0, 2]);
        assert_eq!(text("café"), [1]);
        assert_eq!(text("supper"), [0; 0]);
        assert_eq!(within(&friends, "twelve"), [1]);
        assert_eq!(within(&inbox(), "twelve"), [0]);
    };
    all();
    assert_eq!(index(&site), (3, 0));
    all();
    assert_eq!(index(&site), (0, 0));
    // Several searches in one request do not answer for each other.
    let folder_twelve = json!({"operator": "AND", "conditions": [
        {"inMailbox": friends}, {"text": "twelve"}]});
    let filters = [
        json!({"text": "harbour"}),
        json!({"text": "twelve"}),
        folder_twelve,
        json!({"text": "twelve"}),
    ];
    let calls: Vec<_> = filters
        .iter()
        .map(|filter| json!(["Email/query", {"accountId": local(ALICE), "filter": filter}, "0"]))
        .collect();
    let answer = request(site.service(), site.phone.expose(), json!(calls)).unwrap();
    let found = [0, 1, 2, 3].map(|call| {
        let ids = answer["methodResponses"][call][1]["ids"].as_array();
        ids.unwrap().len()
    });
    assert_eq!(found, [1, 2, 1, 2], "{answer}");
    // What came since is found too.
    deliver(site.service(), TO, lunch);
    let mail = emails(&site);
    assert_eq!(find(&site, &mail, json!({"text": "harbour"})), [0, 3]);
    set(&site, &site.password, json!({"destroy": [&mail[0]]}));
    assert_eq!(find(&site, &mail, json!({"text": "harbour"})), [3]);
}

/// How many texts the index lacks.
fn lacking(site: &Site) -> usize {
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    let version = crate::jmap_request::dispatch::SearchFields::VERSION;
    let args = [
        Value::Bytes(&[0; 16]),
        Value::Bytes(&[0; 16]),
        Value::Bytes(&[0xff; 16]),
        Value::Bytes(&[0xff; 16]),
        Value::Uint(u64::from(version)),
    ]
    .map(Arg::Value);
    let mut count = 0;
    snapshot::service(&mut db, 5000, &EPOCH, |db| {
        snapshot::rows(db, "search_prepare_blobs", &args, |_| {
            count += 1;
            Ok(())
        })
    })
    .unwrap();
    count
}

#[test]
fn upkeep_adds_what_comes_until_it_is_told_to_stop() {
    let site = &Site::new();
    let control = &Control::default();
    std::thread::scope(|scope| {
        let service = site.service();
        let rest = Duration::from_secs(1);
        let upkeep = scope.spawn(move || service.upkeep(rest, &|| true, control));
        let stop = Stop(control);
        for _ in 0..2 {
            deliver(site.service(), TO, MESSAGE);
            let began = Instant::now();
            while lacking(site) > 0 {
                assert!(began.elapsed() < Duration::from_secs(300));
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        drop(stop);
        assert_eq!(upkeep.join().unwrap(), Ok(()));
        // Another process has to begin with the new configuration.
        let service = site.service();
        select(site);
        let end = service.upkeep(rest, &|| true, &Control::default());
        assert_eq!(end, Err(Error::Forbidden));
    });
}

/// The answer to a search for `text` that may leave out messages.
fn search_some(site: &Site, text: &str) -> Json {
    let body = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail",
            crate::jmap_request::PARTIAL_SEARCH],
        "methodCalls": [["Email/query",
            {"accountId": local(ALICE), "filter": {"text": text}}, "0"]],
    });
    let answer = post(site.service(), site.phone.expose(), body).unwrap();
    answer["methodResponses"][0][1].clone()
}

/// What such a search finds, by its place in `mail`, and how many messages it
/// left out.
fn find_some(site: &Site, mail: &[String], text: &str) -> (Vec<usize>, u64) {
    let answer = search_some(site, text);
    let skipped = answer["searchSkipped"].as_u64();
    let skipped = skipped.unwrap_or_else(|| panic!("{answer}"));
    let place = |id| mail.iter().position(|email| id == &json!(email)).unwrap();
    let ids = answer["ids"].as_array().unwrap();
    let mut found: Vec<_> = ids.iter().map(place).collect();
    found.sort_unstable();
    (found, skipped)
}

/// Mail whose every byte is in 217 parts, one within the other.
fn nested(length: usize) -> String {
    let mut mail = "From: carol@sender.test\r\nSubject: Orchard\r\n".to_owned();
    for message in 0..7 {
        for part in 0..31 {
            let boundary = format!("b{message}-{part}-");
            mail += &format!("Content-Type: multipart/mixed; boundary=\"{boundary}\"\r\n");
            mail += &format!("\r\n--{boundary}\r\n");
        }
        if message < 6 {
            mail += "Content-Type: message/rfc822\r\n\r\n";
        }
    }
    mail += "Content-Type: application/octet-stream\r\n\r\n";
    let line = format!("{}\r\n", "x".repeat(76));
    mail + &line.repeat(length / line.len())
}

/// Reading a message for its text may cost `part` times less.
fn costing(part: u64) -> Site {
    let mut site = Site::new();
    let all = &mut site.mail.reading;
    for most in [&mut all.io_bytes, &mut all.records, &mut all.output_bytes] {
        *most /= part;
    }
    site
}

#[test]
fn a_message_too_costly_to_read_does_not_stop_a_search_or_the_index() {
    costly(&costing(64), 16 * 1024);
}

/// With the limits there are. This and the other long form are to be run by
/// hand after a change of what the index reads, and take about a minute each.
#[test]
#[ignore = "takes a minute"]
fn a_message_as_costly_as_may_be_does_not_stop_a_search_or_the_index() {
    costly(&Site::new(), 1024 * 1024);
}

/// Find mail beside a message whose `length` bytes cost too much to read.
fn costly(site: &Site, length: usize) {
    const HARBOUR: &str = "From: carol@sender.test\r\nSubject: Lunch\r\n\r\nAt the harbour.\r\n";
    for mail in [HARBOUR, &nested(length), HARBOUR] {
        deliver(site.service(), TO, mail);
    }
    let mail = emails(site);
    let both = || {
        assert_eq!(find_some(site, &mail, "harbour"), (vec![0, 2], 1));
        assert_eq!(find_some(site, &mail, "orchard"), (vec![1], 0));
    };
    both();
    assert_eq!(index(site), (3, 0));
    assert_eq!(index(site), (0, 0));
    both();
    // A term too short for the index.
    assert_eq!(find_some(site, &mail, "at"), (vec![0, 2], 1));
    // A client that did not ask for less gets no less.
    let args = json!({"filter": {"text": "harbour"}});
    let answer = ask(site.service(), &site.phone, "Email/query", args);
    assert_eq!(
        answer["description"],
        json!("messageInterpretation"),
        "{answer}"
    );
}

/// The limit on the text kept of a message is the index's own.
#[test]
#[ignore = "takes a minute"]
fn the_start_of_a_message_too_large_for_the_index_is_found() {
    let site = Site::new();
    let line = format!("{}\r\n", "x".repeat(76));
    let text = line.repeat(9 * 1024 * 1024 / line.len());
    let large = format!("From: carol@sender.test\r\n\r\nharbour\r\n{text}orchard\r\n");
    let unread = "From: carol@sender.test\r\nSubject: Harbour\r\n\
        Content-Type: message/partial\r\n\r\norchard\r\n";
    for mail in [unread, MESSAGE] {
        deliver(site.service(), TO, mail);
    }
    let mail = emails(&site);
    assert_eq!(find_some(&site, &mail, "harbour"), (vec![0], 0));
    assert_eq!(find_some(&site, &mail, "orchard"), (vec![], 1));
    deliver(site.service(), TO, &large);
    assert_eq!(index(&site), (3, 0));
    assert_eq!(index(&site), (0, 0));
    let mail = emails(&site);
    assert_eq!(find_some(&site, &mail, "harbour"), (vec![0, 2], 0));
    assert_eq!(find_some(&site, &mail, "orchard"), (vec![], 2));
    // What a search found before does not leave out mail from the next.
    assert_eq!(find_some(&site, &mail, "or"), (vec![], 2));
}

#[test]
fn a_search_looks_at_any_number_of_messages() {
    let mut site = naming(32);
    site.mail.handles = 33;
    look_at_all(&site, 40);
}

/// With the limits there are. It is to be run by hand after a change of the
/// search and takes two minutes, or up to 7 on a machine that has other work.
#[test]
#[ignore = "takes minutes"]
fn a_search_looks_at_more_messages_than_the_index_names() {
    look_at_all(&Site::new(), 4200);
}

/// Search `count` messages, which are more than the index names for a term,
/// and more than one snapshot gives the texts of.
fn look_at_all(site: &Site, count: usize) {
    assert!(count > site.mail.handles);
    let relay = Relay::with(&site.run, Role::Frontend, |_| None);
    let run = relay.run();
    std::thread::scope(|scope| {
        for first in 0..4 {
            scope.spawn(move || {
                let place = ["harbour", "field", "wood", "hill"][first];
                for number in (first..count).step_by(4) {
                    let subject = format!("From: carol@sender.test\r\nSubject: Note {number}\r\n");
                    let mail = format!("{subject}\r\nПривет, {place}.\r\n");
                    deliver(site.service(), TO, &mail);
                }
            });
        }
    });
    let found = |text: &str, position: usize| {
        let args = json!({"filter": {"text": text}, "position": position, "calculateTotal": true});
        let mut service = site.service();
        service.store.run = &run;
        let answer = ask(service, &site.phone, "Email/query", args);
        let ids = answer["ids"].as_array();
        let ids = ids.unwrap_or_else(|| panic!("{text}: {answer}")).len();
        (answer["total"].as_u64().unwrap() as usize, ids)
    };
    index_all(site);
    // The index names these, cannot name them all, or knows nothing of two
    // letters.
    assert_eq!(found("harbour", count / 4 - 5), (count / 4, 5));
    for text in ["note", "ПРИВЕТ", "no"] {
        let before = relay.snapshots.load(Ordering::SeqCst);
        assert_eq!(found(text, count - 30), (count, 30), "{text}");
        let begun = relay.snapshots.load(Ordering::SeqCst) - before;
        // One that gets old before it gave them all makes more.
        assert!(begun > count / site.mail.handles, "{text}: {begun}");
    }
    assert_eq!(found(&format!("note {}", count - 1), 0), (1, 1));
    // Mail that comes meanwhile does not put an end to it.
    std::thread::scope(|scope| {
        let sender = scope.spawn(|| {
            for _ in 0..5 {
                deliver(site.service(), TO, MESSAGE);
            }
        });
        while !sender.is_finished() {
            assert_eq!(found("note", 0), (count, count.min(256)));
        }
    });
}

#[test]
fn a_search_that_may_leave_out_messages_does_not_leave_out_a_failure() {
    let mut site = Site::new();
    let large = "x".repeat(76) + "\r\n";
    let large = large.repeat(9 * 1024 * 1024 / large.len());
    // A search passes over what is not text at little cost.
    let large = format!("Content-Type: application/octet-stream\r\n\r\n{large}");
    for text in ["\r\nAt the harbour.\r\n", &large] {
        let mail = format!("From: carol@sender.test\r\n{text}");
        deliver(site.service(), TO, &mail);
    }
    let mail = emails(&site);
    assert_eq!(find_some(&site, &mail, "harbour"), (vec![0], 0));
    // The large message does not fit into this memory.
    site.budget = Budget::new(8 << 20).unwrap();
    let answer = search_some(&site, "harbour");
    let failed = json!({"type": "serverFail", "description": "storageWorkLimit"});
    assert_eq!(answer, failed);
    // The index says the same, and has nothing of the message then.
    let mut entropy = SystemEntropy::try_new().unwrap();
    let job = Instant::now() + Duration::from_secs(300);
    let mut pass = Pass::default();
    let mut added = [0; 2].map(|_| site.service().index_next(&mut pass, job, &mut entropy));
    added.sort_by_key(|added| added.is_err());
    assert_eq!(added, [Ok(true), Err(Error::Capacity)]);
    site.budget = budget();
    assert_eq!(index(&site), (1, 0));
    assert_eq!(find_some(&site, &mail, "harbour"), (vec![0], 0));
}

#[test]
fn a_message_cannot_say_that_the_index_has_only_a_part_of_it() {
    let site = Site::new();
    let odd = "From: carol@sender.test\r\nSubject: \u{1}\u{2}\u{3}\r\n\r\n\
        \u{1}\u{2}\u{3}\r\n\r\nAt the harbour.\r\n";
    for mail in [odd, MESSAGE] {
        deliver(site.service(), TO, mail);
    }
    let mail = emails(&site);
    let both = || {
        assert_eq!(find(&site, &mail, json!({"text": "noon"})), [1]);
        assert_eq!(find(&site, &mail, json!({"text": "harbour"})), [0]);
        assert_eq!(find_some(&site, &mail, "supper"), (vec![], 0));
    };
    both();
    assert_eq!(index(&site), (2, 0));
    both();
}

#[test]
fn a_message_that_comes_into_the_index_during_a_search_is_not_left_out() {
    let site = Site::new();
    let unread = "From: carol@sender.test\r\nSubject: Harbour\r\n\
        Content-Type: message/partial\r\n\r\norchard\r\n";
    deliver(site.service(), TO, unread);
    let email = all(&site, EmailScope::All, true, 1).0[0];
    view(&site, ALICE, |view| {
        let found = view.search_candidates(newest(0, 10), Some("harbour"));
        assert_eq!(found.unwrap().ids, [email]);
        use_up(view, email);
        assert_eq!(index(&site), (1, 0));
        view.search_room().unwrap();
        view.prefetch(&[email]).unwrap();
        // The index has a part of it now, and the term is there.
        assert_eq!(view.search_incomplete(email), Ok(false));
    });
    // In the state the search began in it needs not look again.
    view(&site, ALICE, |view| {
        let found = view.search_candidates(newest(0, 10), Some("orchard"));
        assert_eq!(found.unwrap().ids, [email]);
        view.prefetch(&[email]).unwrap();
        assert_eq!(view.search_incomplete(email), Ok(true));
    });
}

/// Both queries of the search give the first `most` texts and no more.
fn naming(most: usize) -> Site {
    let texts = format!("limit {most} scan 4096");
    let emails = format!("limit {most} scan 256");
    Site::with(limited(&[
        ("search_candidate_blobs", "limit 4096 scan 4096", &texts),
        ("search_candidates", "limit 4096 scan 256", &emails),
    ]))
}

#[test]
fn a_search_counts_every_message_that_has_no_whole_text_in_the_index() {
    let site = naming(3);
    for _ in 0..5 {
        let unread = "From: carol@sender.test\r\nContent-Type: message/partial\r\n\r\nNote\r\n";
        deliver(site.service(), TO, unread);
    }
    let lunch = "From: carol@sender.test\r\n\r\nAt the harbour.\r\n";
    deliver(site.service(), TO, lunch);
    let mail = emails(&site);
    assert_eq!(find_some(&site, &mail, "harbour"), (vec![5], 5));
    assert_eq!(index(&site), (6, 0));
    assert_eq!(find_some(&site, &mail, "harbour"), (vec![5], 5));
}

#[test]
fn a_search_finds_more_messages_than_the_index_names() {
    let site = naming(3);
    for count in 1..=5 {
        deliver(site.service(), TO, MESSAGE);
        assert_eq!(index(&site), (1, 0));
        let mail = emails(&site);
        let all: Vec<_> = (0..count).collect();
        assert_eq!(find(&site, &mail, json!({"text": "noon"})), all);
    }
}

#[test]
fn a_long_reading_goes_on_as_long_as_the_account_is_the_same() {
    let site = Site::new();
    deliver(site.service(), TO, MESSAGE);
    let whole = |pin: &mut crate::store_fs::PinnedBlob<'_, '_>| {
        use crate::ports::BlobReader;
        pin.len()
    };
    let email = view(&site, ALICE, |view| {
        let query = EmailQuery {
            scope: EmailScope::All,
            after: None,
            before: None,
            ascending: true,
            position: 0,
            limit: 1,
            calculate_total: false,
        };
        let email = view.query(query).unwrap().ids[0];
        let length = view.body(email, whole).unwrap().unwrap();
        for _ in 0..1500 {
            assert_eq!(view.body(email, whole), Ok(Some(length)));
        }
        assert!(!view.moved());
        let before = view.identity();
        deliver(site.service(), TO, MESSAGE);
        let failed = (0..1024).find_map(|_| view.body(email, whole).err());
        assert_eq!(failed, Some(Error::Conflict));
        assert!(view.moved());
        // It begins again in the state there is now, which has all of its
        // room left.
        assert!(!view.moved());
        assert!(view.identity().committed_sequence > before.committed_sequence);
        deliver(site.service(), TO, MESSAGE);
        for _ in 0..1024 {
            assert_eq!(view.body(email, whole), Ok(Some(length)));
        }
        email
    });
    // The device is looked at again too.
    let device = Presented::parse(site.phone.expose()).unwrap();
    let mut entropy = SystemEntropy::try_new().unwrap();
    let end = Instant::now() + Duration::from_secs(300);
    let service = site.service();
    let read = service.view(ALICE, &device, end, &mut entropy, |view| {
        let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
        let id = device.id();
        let revoke = [ALICE.as_bytes(), id.as_bytes(), &EPOCH].map(|id| Value::Bytes(id));
        call(&mut db, "device_revoke", &revoke).unwrap();
        let failed = (0..1025).find_map(|_| view.body(email, whole).err());
        assert_eq!(failed, Some(Error::Forbidden));
    });
    assert_eq!(read, Err(Error::Forbidden));
}

/// One way of reading an email or what lists it.
type Part = fn(&mut View<'_, '_>, EmailId) -> Result<(), Error>;

#[test]
fn a_reading_goes_on_past_the_age_of_a_snapshot() {
    let mut site = Site::new();
    for _ in 0..2 {
        deliver(site.service(), TO, MESSAGE);
    }
    let some = all(&site, EmailScope::All, true, 1).0;
    let (gone, stays) = (some[0], some[1]);
    site.store.stop();
    site.store.set("snapshot-max-ms 3000");
    site.store.start();
    let wait = || std::thread::sleep(Duration::from_millis(3100));
    let whole = |view: &mut View<'_, '_>| view.body(stays, |_| ());
    let parts: [Part; 10] = [
        |view, _| view.mailboxes().map(drop),
        |view, _| view.submission(SubmissionId::from_bytes([1; 16])).map(drop),
        |view, _| {
            let query = SubmissionQuery {
                identity: IDENTITY,
                after: 0,
                before: i64::MAX,
                ascending: false,
                position: 0,
                limit: 10,
                calculate_total: false,
            };
            view.query_submissions(query).map(drop)
        },
        |view, _| view.query(newest(0, 10)).map(drop),
        |view, email| view.prefetch(&[email]),
        |view, email| {
            let thread = view.email(email)?.unwrap().thread;
            view.thread_emails(thread, None, 10).map(drop)
        },
        |view, email| view.email_mailboxes(email, None, 10).map(drop),
        |view, email| view.email_keywords(email, None, 10).map(drop),
        |view, email| {
            let unlimited = td_alloc::Alloc::UNLIMITED;
            view.authentication(&unlimited, email).map(drop)
        },
        |view, _| {
            view.search_candidates(newest(0, 10), Some("noon"))
                .map(drop)
        },
    ];
    std::thread::scope(|scope| {
        for (at, part) in parts.into_iter().enumerate() {
            let site = &site;
            scope.spawn(move || {
                view(site, ALICE, |view| {
                    let before = view.identity();
                    wait();
                    assert_eq!(part(view, stays), Ok(()), "{at}");
                    assert_eq!(view.identity(), before);
                })
            });
        }
    });
    view(&site, ALICE, |view| {
        let found = view.search_candidates(newest(0, 10), Some("noon"));
        assert_eq!(found.unwrap().ids.len(), 2);
        view.search_room().unwrap();
        view.prefetch(&[gone, stays]).unwrap();
        wait();
        let gone_id = &emails(&site)[0];
        set(&site, &site.password, json!({"destroy": [gone_id]}));
        // A search goes on without what was removed.
        view.search_on().unwrap();
        assert!(!view.prefetched(gone));
        assert!(view.prefetched(stays));
        assert_eq!(whole(view), Ok(Some(())));
        assert!(!view.moved());
        // Nor does it matter that the snapshot is old just after it looked.
        view.search_room().unwrap();
        let serves = std::mem::replace(&mut view.serves, Duration::ZERO);
        deliver(site.service(), TO, MESSAGE);
        view.prefetch(&[stays]).unwrap();
        assert!(view.prefetched(stays));
        view.serves = serves;
        // Nothing else does.
        deliver(site.service(), TO, MESSAGE);
        wait();
        assert_eq!(view.mailboxes().map(drop), Err(Error::Conflict));
        assert!(view.moved());
        assert_eq!(view.mailboxes().map(drop), Ok(()));
    });
}

/// Read `email` until the snapshot has given nearly all of its handles, so
/// that the next search has to look for room in another.
fn use_up(view: &mut View<'_, '_>, email: EmailId) {
    for _ in 0..1000 {
        assert_eq!(view.body(email, |_| ()), Ok(Some(())));
    }
}

fn newest(position: u64, limit: usize) -> EmailQuery {
    EmailQuery {
        scope: EmailScope::All,
        after: None,
        before: None,
        ascending: false,
        position,
        limit,
        calculate_total: false,
    }
}

#[test]
fn a_page_behind_another_belongs_to_the_state_it_is_read_in() {
    let site = naming(3);
    for _ in 0..5 {
        deliver(site.service(), TO, MESSAGE);
    }
    assert_eq!(index(&site), (5, 0));
    // The index names too many texts to list them, so in both searches the
    // pages are of all there are.
    for term in [None, Some("noon")] {
        let (mail, _) = all(&site, EmailScope::All, false, 10);
        view(&site, ALICE, |view| {
            let first = view.search_candidates(newest(0, 2), term).unwrap();
            assert_eq!(first.ids, mail[..2]);
            assert_eq!(view.query(newest(0, 2)).unwrap().ids, mail[..2]);
            let before = view.identity();
            use_up(view, mail[0]);
            deliver(site.service(), TO, MESSAGE);
            view.search_room().unwrap();
            assert_ne!(view.identity(), before);
            // The query counts from the start of what there is now. The
            // search leaves none out and gives none twice.
            assert_eq!(view.query(newest(2, 2)).unwrap().ids, mail[1..3]);
            let second = view.search_candidates(newest(2, 2), term).unwrap();
            assert_eq!(second.ids, mail[2..4]);
        });
    }
}

#[test]
fn a_text_of_the_index_is_read_again_in_another_snapshot() {
    use crate::admission::work::{Charge, Meter};
    let site = Site::new();
    deliver(site.service(), TO, MESSAGE);
    assert_eq!(index(&site), (1, 0));
    let email = all(&site, EmailScope::All, true, 1).0[0];
    view(&site, ALICE, |view| {
        let clock = RuntimeClock::new();
        let end = clock.deadline_before(Instant::now() + Duration::from_secs(300));
        let much = Charge {
            io_bytes: 1 << 30,
            records: 1 << 30,
            ..Charge::default()
        };
        let mut work = Meter::new(end.unwrap(), much);
        let mut there = |view: &mut View<'_, '_>| {
            let fields = view.search_fields(email, &mut work, &clock);
            fields.map(|fields| fields.is_some())
        };
        assert_eq!(there(view), Ok(true));
        use_up(view, email);
        // The account is the same in the next snapshot, which gives handles
        // of its own.
        view.search_room().unwrap();
        assert_eq!(there(view), Ok(true));
    });
}

#[test]
fn a_row_of_the_index_that_contradicts_its_text_is_not_believed() {
    use crate::admission::work::{Charge, Meter};
    let partly = "case when incomplete then false else true end as incomplete";
    let lies = ("search_descriptors", "incomplete", partly);
    let site = Site::with(limited(&[lies]));
    let unread = "From: carol@sender.test\r\nContent-Type: message/partial\r\n\r\nNote\r\n";
    for mail in [MESSAGE, unread] {
        deliver(site.service(), TO, mail);
    }
    assert_eq!(index(&site), (2, 0));
    let mail = all(&site, EmailScope::All, true, 2).0;
    view(&site, ALICE, |view| {
        let clock = RuntimeClock::new();
        let end = clock.deadline_before(Instant::now() + Duration::from_secs(300));
        let much = Charge {
            io_bytes: 1 << 30,
            records: 1 << 30,
            ..Charge::default()
        };
        let mut work = Meter::new(end.unwrap(), much);
        for email in mail {
            view.prefetch(&[email]).unwrap();
            let fields = view.search_fields(email, &mut work, &clock).unwrap();
            assert!(fields.is_none());
        }
    });
}

#[test]
fn what_a_search_holds_counts_against_the_memory() {
    use crate::admission::work::{Charge, Meter};
    let site = Site::new();
    let words = "harbour ".repeat(9).trim_end().to_owned() + "\r\n";
    let long = format!("From: carol@sender.test\r\n\r\n{}", words.repeat(40_000));
    deliver(site.service(), TO, &long);
    assert_eq!(index(&site), (1, 0));
    let email = all(&site, EmailScope::All, true, 1).0[0];
    let device = Presented::parse(site.password.expose()).unwrap();
    let clock = RuntimeClock::new();
    let end = Instant::now() + Duration::from_secs(300);
    let until = clock.deadline_before(end).unwrap();
    let read = |budget: usize| {
        let budget = Budget::new(budget).unwrap();
        let mut service = site.service();
        service.store.budget = &budget;
        let mut entropy = SystemEntropy::try_new().unwrap();
        service.view(ALICE, &device, end, &mut entropy, |view| {
            let much = Charge {
                io_bytes: 1 << 30,
                records: 1 << 30,
                output_bytes: 1 << 30,
                unlinks: 0,
            };
            view.prefetch(&[email]).unwrap();
            let fields = view.search_fields(email, &mut Meter::new(until, much), &clock);
            fields.map(|fields| fields.is_some())
        })
    };
    assert_eq!(read(16 << 20), Ok(Ok(true)));
    assert_eq!(read(2 << 20), Ok(Err(Error::Capacity)));
}

#[test]
fn an_email_that_came_into_a_folder_after_the_last_change_is_damage() {
    let changed = "m.changed as membership_changed";
    let ahead = "m.changed + 1000 as membership_changed";
    for (name, ascending, term) in [
        ("email_page_asc_in", true, None),
        ("email_page_desc_in", false, None),
        ("search_candidates_in", true, Some("noon")),
        ("search_unprepared_in", true, Some("noon")),
    ] {
        let site = Site::with(limited(&[(name, changed, ahead)]));
        deliver(site.service(), TO, MESSAGE);
        if name == "search_candidates_in" {
            assert_eq!(index(&site), (1, 0));
        }
        let device = Presented::parse(site.phone.expose()).unwrap();
        let mut entropy = SystemEntropy::try_new().unwrap();
        let end = Instant::now() + Duration::from_secs(300);
        let service = site.service();
        let read = service.view(ALICE, &device, end, &mut entropy, |view| {
            let folder = view.mailboxes().unwrap()[0].id;
            let query = EmailQuery {
                scope: EmailScope::Mailbox(folder),
                ascending,
                ..newest(0, 10)
            };
            let page = view.search_candidates(query, term);
            page.map(|page| page.ids.len())
        });
        assert_eq!(read, Err(Error::Corrupt), "{name}");
    }
}

#[test]
fn a_list_shows_the_header_of_a_large_message_without_reading_the_rest() {
    use crate::ports::BlobReader;
    let site = Site::new();
    let line = format!("{}\r\n", "y".repeat(76));
    let field = |bytes: usize| format!("X-Long: {}\r\n", "z".repeat(900)).repeat(bytes / 910);
    let start = "From: carol@sender.test\r\n";
    for header in [0, 100_000] {
        let mail = format!(
            "{start}{}Subject: Large\r\n\r\n{}",
            field(header),
            line.repeat(20_000)
        );
        deliver(site.service(), TO, &mail);
    }
    let mail = emails(&site);
    let subject = |email: &str| {
        let args = json!({"ids": [email], "properties": ["subject"]});
        ask(site.service(), &site.phone, "Email/get", args)
    };
    for email in &mail {
        assert_eq!(subject(email)["list"][0]["subject"], json!("Large"));
    }
    let email = all(&site, EmailScope::All, true, 1).0[0];
    view(&site, ALICE, |view| {
        let read = view.beginning(email, 100_000, |pin| {
            let mut bytes = [0; 24];
            assert_eq!(pin.read_at(0, &mut bytes), Ok(24));
            assert!(bytes.starts_with(b"Return-Path:"));
            assert_eq!(pin.read_at(99_990, &mut bytes), Ok(10));
            assert_eq!(pin.read_at(100_000, &mut []), Ok(0));
            pin.read_at(100_000, &mut bytes)
        });
        assert_eq!(read, Ok(Some(Err(Error::Capacity))));
    });
}

/// Alice's search with `args`, by a client that takes the answer in steps.
fn step(site: &Site, text: &str, args: &Json) -> Json {
    step_of(site, &json!({"text": text}), args)
}

fn step_of(site: &Site, filter: &Json, args: &Json) -> Json {
    let args = args.to_string();
    let rest = args[1..].trim_start_matches('}');
    let comma = if rest.is_empty() { "}" } else { "," };
    let account = local(ALICE);
    let args = format!("{{\"accountId\":\"{account}\",\"filter\":{filter}{comma}{rest}");
    let args: Json = args.parse().unwrap();
    let body = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail",
            crate::jmap_request::PARTIAL_SEARCH, crate::jmap_request::SEARCH_STEPS],
        "methodCalls": [["Email/query", args, "0"]],
    });
    let answer = post(site.service(), site.phone.expose(), body).unwrap();
    answer["methodResponses"][0][1].clone()
}

fn found(answer: &Json) -> Vec<String> {
    let ids = answer["ids"].as_array();
    let ids = ids.unwrap_or_else(|| panic!("{answer}"));
    ids.iter()
        .map(|id| id.as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn a_total_that_takes_too_long_is_left_out_of_an_answer() {
    let mut site = Site::new();
    let unread = "From: carol@sender.test\r\nContent-Type: message/partial\r\n\r\nNote\r\n";
    for mail in [unread, MESSAGE, MESSAGE, MESSAGE] {
        deliver(site.service(), TO, mail);
    }
    let mut newest = emails(&site);
    newest.reverse();
    let search = |site: &Site, text: &str, limit: usize| {
        let args = json!({"filter": {"text": text}, "limit": limit, "calculateTotal": true});
        let answer = ask(site.service(), &site.phone, "Email/query", args);
        assert_eq!(found(&answer), newest[..limit], "{answer}");
        assert_eq!(answer["searchNext"], json!(null));
        answer["total"].clone()
    };
    // The page is there before what cannot be read is met.
    assert_eq!(search(&site, "noon", 2), json!(null));
    set(&site, &site.password, json!({"destroy": [&newest[3]]}));
    for text in ["noon", "no"] {
        for indexed in [false, true] {
            if indexed {
                index(&site);
            }
            assert_eq!(search(&site, text, 2), json!(3), "{text}");
            let time = std::mem::replace(&mut site.mail.searching, Duration::ZERO);
            assert_eq!(search(&site, text, 2), json!(null), "{text}");
            // The time is over, and there is nothing left to look at.
            assert_eq!(search(&site, text, 3), json!(3), "{text}");
            site.mail.searching = time;
        }
    }
}

#[test]
fn a_search_goes_on_in_steps_and_leaves_nothing_out() {
    let mut site = naming(4);
    site.mail.searching = Duration::ZERO;
    let other = "From: carol@sender.test\r\nSubject: Lunch\r\n\r\nAt the harbour.\r\n";
    for mail in [other, MESSAGE, other, MESSAGE, MESSAGE, MESSAGE, other] {
        deliver(site.service(), TO, mail);
    }
    index(&site);
    let mail = emails(&site);
    let order = |ascending: bool| json!([{"property": "receivedAt", "isAscending": ascending}]);
    // The index names three of them, not all, or knows nothing of two letters.
    let texts: [(&str, &[usize], usize); 4] = [
        ("harbour", &[0, 2, 6], 3),
        ("noon", &[1, 3, 4, 5], 7),
        ("ha", &[0, 2, 6], 7),
        ("qx", &[], 7),
    ];
    for (text, places, looked) in texts {
        for ascending in [true, false] {
            let mut all: Vec<_> = places.iter().map(|at| mail[*at].clone()).collect();
            if !ascending {
                all.reverse();
            }
            let (mut ids, mut from, mut steps) = (Vec::new(), json!(null), 0);
            loop {
                let args = json!({"sort": order(ascending), "searchFrom": from,
                    "position": ids.len(), "limit": 10, "calculateTotal": true});
                let answer = step(&site, text, &args);
                assert_eq!(answer["position"], json!(ids.len()), "{answer}");
                assert_eq!(answer["total"], json!(null), "{answer}");
                ids.extend(found(&answer));
                steps += 1;
                assert!(steps <= looked, "{text}");
                from = answer["searchNext"].clone();
                if from == json!(null) {
                    break;
                }
            }
            // Each step looks at one message, however little time it has.
            assert_eq!((ids, steps), (all, looked), "{text}");
        }
    }
    // A later page asked for without a place is looked for until it begins.
    let args = json!({"limit": 1, "position": 2});
    let begins = step(&site, "ha", &args);
    assert_eq!((found(&begins).len(), &begins["position"]), (0, &json!(2)));
    let from = begins["searchNext"].clone();
    let args = json!({"limit": 1, "position": 2, "searchFrom": from});
    let next = step(&site, "ha", &args);
    assert_eq!((found(&next).len(), &next["position"]), (0, &json!(2)));
    // With time enough a page is full, and says where the next begins.
    site.mail.searching = Duration::from_secs(60);
    let first = step(&site, "ha", &json!({"limit": 2}));
    assert_eq!(found(&first), [mail[6].clone(), mail[2].clone()]);
    // What the place names can go, and new mail can come.
    set(&site, &site.password, json!({"destroy": [&mail[2]]}));
    deliver(site.service(), TO, other);
    let from = first["searchNext"].clone();
    let args = json!({"limit": 2, "position": 2, "searchFrom": from});
    let last = step(&site, "ha", &args);
    assert_eq!(found(&last), [mail[0].clone()]);
    assert_eq!(last["searchNext"], json!(null));
    site.mail.searching = Duration::ZERO;
    // A client that does not take steps gets the whole page.
    let args = json!({"filter": {"text": "qx"}});
    let answer = ask(site.service(), &site.phone, "Email/query", args);
    assert_eq!(found(&answer), [""; 0]);
    // With time enough there is one step.
    site.mail.searching = Duration::from_secs(60);
    let answer = step(&site, "qx", &json!({"calculateTotal": true}));
    assert_eq!(
        (&answer["total"], &answer["searchNext"]),
        (&json!(0), &json!(null))
    );
}

#[test]
fn a_search_in_steps_finds_what_one_without_finds_while_mail_comes_and_goes() {
    for ascending in [true, false] {
        for text in ["harbour", "ha"] {
            let mut site = naming(20);
            site.mail.searching = Duration::ZERO;
            let other = "From: carol@sender.test\r\n\r\nAt the harbour.\r\n";
            for number in 0..11 {
                deliver(
                    site.service(),
                    TO,
                    [other, MESSAGE][usize::from(number % 4 == 1)],
                );
            }
            index(&site);
            let mut mail = emails(&site);
            if !ascending {
                mail.reverse();
            }
            let sort = json!([{"property": "receivedAt", "isAscending": ascending}]);
            let (mut ids, mut from, mut steps) = (Vec::new(), json!(null), 0);
            loop {
                let args = json!({"sort": sort.clone(), "searchFrom": from,
                    "position": ids.len(), "limit": 50});
                let answer = step(&site, text, &args);
                ids.extend(found(&answer));
                steps += 1;
                assert!(steps <= 13, "{answer}");
                from = answer["searchNext"].clone();
                if from == json!(null) {
                    break;
                }
                if steps == 5 {
                    // One is found already, one is where the search stopped
                    // last, and one is behind that.
                    let last = ids.last().unwrap().clone();
                    let gone = [&ids[0], &last, &mail[8]];
                    let done = set(&site, &site.password, json!({"destroy": gone}));
                    assert_eq!(done["destroyed"].as_array().unwrap().len(), 3);
                    deliver(site.service(), TO, other);
                }
            }
            assert!(steps > 6, "{steps}");
            let args = json!({"filter": {"text": text}, "sort": sort, "limit": 50});
            let answer = ask(site.service(), &site.phone, "Email/query", args);
            let mut whole = found(&answer);
            // What came is behind the place in the one order and before it in
            // the other. What was found and then deleted is no longer there.
            let left = emails(&site);
            let new = left.last().unwrap();
            assert_eq!(ids.contains(new), ascending);
            whole.retain(|id| ascending || id != new);
            assert_eq!(ids.iter().filter(|id| !left.contains(id)).count(), 2);
            ids.retain(|id| left.contains(id));
            assert_eq!(ids, whole, "{text} {ascending}");
        }
    }
}

#[test]
fn a_search_goes_on_only_from_a_place_of_its_own() {
    let mut site = Site::new();
    site.mail.searching = Duration::ZERO;
    for _ in 0..3 {
        deliver(site.service(), TO, MESSAGE);
    }
    let next = step(&site, "noon", &json!({}))["searchNext"].clone();
    let refused = json!({"type": "invalidArguments"});
    let place = next.as_str().unwrap();
    for text in [
        "",
        &place[1..],
        &format!("{place}0"),
        &place.replacen('0', "g", 1),
    ] {
        let answer = step(&site, "noon", &json!({"searchFrom": text}));
        assert_eq!(answer, refused, "{text}");
    }
    // Without a text there is no search to go on with.
    assert_eq!(
        step_of(&site, &json!({}), &json!({"searchFrom": next.clone()})),
        refused
    );
    // Nor for a client that did not say that it takes steps.
    let args = json!({"filter": {"text": "noon"}, "searchFrom": next.clone()});
    let answer = ask(site.service(), &site.phone, "Email/query", args);
    assert_eq!(answer, refused);
    // The time in it is not one the filter has.
    let place = format!("{}{}", "0".repeat(16), &place[16..]);
    let filter = json!({"operator": "AND", "conditions": [
        {"text": "noon"}, {"after": "2020-01-01T00:00:00Z"}]});
    let answer = step_of(&site, &filter, &json!({"searchFrom": place}));
    assert_eq!(answer, refused);
}

#[test]
fn what_is_behind_a_place_is_the_rest_of_the_list() {
    let site = naming(4);
    for _ in 0..5 {
        deliver(site.service(), TO, MESSAGE);
    }
    let lunch = "From: carol@sender.test\r\n\r\nAt the harbour.\r\n";
    for _ in 0..3 {
        deliver(site.service(), TO, lunch);
    }
    index(&site);
    // The index names the last three, too many to list, or is not asked.
    for (term, first) in [(Some("harbour"), 5), (Some("noon"), 0), (None, 0)] {
        for ascending in [true, false] {
            let query = |position, limit| EmailQuery {
                ascending,
                ..newest(position, limit)
            };
            view(&site, ALICE, |view| {
                let all = view.search_behind(query(0, 10), term, None).unwrap().ids;
                assert_eq!(all.len(), 8 - first);
                view.prefetch(&all).unwrap();
                let places: Vec<_> = all.iter().map(|id| view.place(*id).unwrap()).collect();
                for (at, place) in places.into_iter().enumerate() {
                    let mut rest = Vec::new();
                    loop {
                        let query = query(rest.len() as u64, 2);
                        let page = view.search_behind(query, term, Some(place)).unwrap();
                        rest.extend(page.ids);
                        if !page.has_more {
                            break;
                        }
                    }
                    assert_eq!(rest, all[at + 1..]);
                }
            });
        }
    }
}

#[test]
fn a_blank_search_says_where_its_next_page_begins() {
    let site = Site::new();
    for _ in 0..5 {
        deliver(site.service(), TO, MESSAGE);
    }
    let mut mail = emails(&site);
    mail.reverse();
    for text in ["", " "] {
        let (mut ids, mut from) = (Vec::new(), json!(null));
        for places in [0..2, 2..4, 4..5] {
            let args = json!({"limit": 2, "position": ids.len(), "searchFrom": from});
            let answer = step(&site, text, &args);
            assert_eq!(answer["position"], json!(places.start));
            assert_eq!(found(&answer), mail[places]);
            ids.extend(found(&answer));
            from = answer["searchNext"].clone();
            assert_eq!(from == json!(null), ids.len() == 5);
        }
        assert_eq!((ids, from), (mail.clone(), json!(null)));
        // The last page can be full.
        assert_eq!(
            step(&site, text, &json!({"limit": 5}))["searchNext"],
            json!(null)
        );
    }
}

#[test]
fn the_messages_that_steps_skip_add_up_to_those_of_one_search() {
    let mut site = Site::new();
    let unread = "From: carol@sender.test\r\nContent-Type: message/partial\r\n\r\nNote\r\n";
    let other = "From: carol@sender.test\r\n\r\nAt the harbour.\r\n";
    // The newest is first in a list: two there cannot be read, and four are
    // behind the two that fill a page.
    let mail = [
        unread, MESSAGE, unread, other, MESSAGE, unread, unread, MESSAGE, unread, MESSAGE, unread,
    ];
    for mail in mail {
        deliver(site.service(), TO, mail);
    }
    index(&site);
    let long = site.mail.searching;
    for text in ["noon", "no"] {
        let whole = search_some(&site, text);
        assert_eq!(whole["searchSkipped"], json!(6), "{whole}");
        for (time, limit) in [
            (long, 1),
            (long, 2),
            (long, 3),
            (long, 9),
            (Duration::ZERO, 2),
        ] {
            site.mail.searching = time;
            let (mut ids, mut skipped, mut from) = (Vec::new(), Vec::new(), json!(null));
            loop {
                let args = json!({"limit": limit, "position": ids.len(), "searchFrom": from,
                    "calculateTotal": true});
                let answer = step(&site, text, &args);
                assert_eq!(answer["total"], json!(null), "{answer}");
                ids.extend(found(&answer));
                skipped.push(answer["searchSkipped"].as_u64().unwrap());
                assert!(skipped.len() <= 12, "{answer}");
                from = answer["searchNext"].clone();
                if from == json!(null) {
                    break;
                }
            }
            assert_eq!(ids, found(&whole), "{text} {limit}");
            assert_eq!(skipped.iter().sum::<u64>(), 6, "{text} {limit} {skipped:?}");
            if (time, limit) == (long, 2) {
                assert_eq!(skipped, [2, 3, 1], "{text}");
            }
        }
        site.mail.searching = long;
        // Without a page there is no place, and all are counted.
        let args = json!({"limit": 0, "calculateTotal": true});
        assert_eq!(step(&site, text, &args)["searchSkipped"], json!(6));
    }
}
