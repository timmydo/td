//! Searching the text of messages, with and without the index.
use super::{
    super::Pass,
    changes::{ask, emails, folder, inbox, set, TO},
    *,
};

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
