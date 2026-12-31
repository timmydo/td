//! A made-up server, and what is taken from it.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
use super::*;
use std::{
    cell::{Cell, RefCell},
    cmp::Ordering,
    time::Duration,
};
use td_json::{json, Json};

pub(crate) const SESSION: &str = "https://old.test/.well-known/jmap";
const API: &str = "https://old.test/jmap/";

pub(crate) struct Mail {
    pub id: String,
    pub thread: String,
    pub folders: Vec<String>,
    pub keywords: Vec<String>,
    /// In milliseconds since 1970.
    pub received: i64,
    pub bytes: Vec<u8>,
    /// What is said of these fields instead.
    pub wrong: Vec<(&'static str, String)>,
    /// What always comes instead of its bytes.
    pub breaks: Option<Error>,
}

/// An account of a server that speaks JMAP as the old version does.
pub(crate) struct Fake {
    pub account: String,
    pub folders: Vec<Json>,
    pub mail: Vec<Mail>,
    /// How many requests came, and what the one of this number gets.
    pub asked: usize,
    /// How many of them were for the folders.
    pub lists: usize,
    pub fails: Option<(usize, Error)>,
    /// The most messages it lists at once.
    pub most: usize,
    /// The most messages or folders that one may ask about at once, what it
    /// says that this is, and how often it had to refuse more messages.
    pub objects: usize,
    pub stated: Option<&'static str>,
    /// It takes one call at a time, and says so.
    pub single: bool,
    pub refusals: usize,
    /// A folder that is deleted before the request of this number, if that
    /// lists some of them.
    pub gone: Option<(usize, String)>,
    /// A message gets another time before the request of this number.
    pub moves: Option<(usize, String, i64)>,
    /// What is said instead of an answer.
    pub says: Option<String>,
    /// How many calls get this error in an answer that is a good one, and
    /// what those are.
    pub errs: (usize, &'static str, &'static str),
    /// Messages that go away between the list and what it says of them.
    pub vanish: Vec<String>,
    /// Where it lists messages without a time: before all others, or behind
    /// them, or in the place of the time that it keeps to itself.
    pub undated: Ordering,
    /// Whether a filter by time lets these in.
    pub lets_in: bool,
    /// Messages that it counts and does not list before the request of this
    /// number.
    pub hidden: Vec<(String, usize)>,
    /// What it says as the number of all messages, if that is another.
    pub total: Option<&'static str>,
    /// How often it fails at this call when that is asked to count.
    pub uncounted: (usize, &'static str),
    /// It does not say which ids it has nothing for.
    pub mute: bool,
}

impl Default for Fake {
    fn default() -> Self {
        Self {
            account: "one".into(),
            folders: vec![folder("in", "Inbox", None, Some("inbox"))],
            mail: Vec::new(),
            asked: 0,
            lists: 0,
            fails: None,
            most: usize::MAX,
            objects: usize::MAX,
            stated: None,
            single: false,
            refusals: 0,
            gone: None,
            moves: None,
            says: None,
            errs: (0, "", ""),
            vanish: Vec::new(),
            undated: Ordering::Equal,
            lets_in: true,
            hidden: Vec::new(),
            total: None,
            uncounted: (0, ""),
            mute: false,
        }
    }
}

pub(crate) fn folder(id: &str, name: &str, parent: Option<&str>, role: Option<&str>) -> Json {
    json!({
        "id": id, "name": name, "parentId": parent, "role": role,
        "sortOrder": 3, "isSubscribed": true, "totalEmails": 1
    })
}

pub(crate) fn mail(id: &str, received: i64) -> Mail {
    Mail {
        id: id.into(),
        thread: format!("t-{id}"),
        folders: vec!["in".into()],
        keywords: vec!["$seen".into()],
        received,
        bytes: format!("Subject: {id}\r\n\r\nText of {id}.\r\n").into_bytes(),
        wrong: Vec::new(),
        breaks: None,
    }
}

fn date(milliseconds: i64) -> String {
    let civil = td_civil::unix_to_civil_utc_checked(milliseconds.div_euclid(1000)).unwrap();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        civil.year,
        civil.month,
        civil.day,
        civil.hour,
        civil.minute,
        civil.second,
        milliseconds.rem_euclid(1000)
    )
}

fn set(names: &[String]) -> String {
    let one = |name| format!("{}:true", Text(name));
    let all: Vec<_> = names.iter().map(|name| one(name)).collect();
    format!("{{{}}}", all.join(","))
}

impl Mail {
    fn is_dated(&self) -> bool {
        let mut wrong = self.wrong.iter();
        !wrong.any(|(field, _)| *field == "receivedAt")
    }
}

impl Fake {
    pub fn say(&mut self, ask: Ask<'_>) -> Result<Vec<u8>, Error> {
        self.asked += 1;
        if let Some((_, id, time)) = self.moves.take_if(|(at, ..)| *at == self.asked) {
            let mut mail = self.mail.iter_mut();
            mail.find(|mail| mail.id == id).unwrap().received = time;
        }
        if let Some((_, error)) = self.fails.filter(|(at, _)| *at == self.asked) {
            return Err(error);
        }
        if let Some(said) = self.says.take() {
            return Ok(said.into_bytes());
        }
        if ask.url == SESSION {
            let account = Text(&self.account);
            let stated = match (self.single, self.stated) {
                (true, _) => "\"maxCallsInRequest\":1".to_owned(),
                (false, Some(most)) => format!("\"maxObjectsInGet\":{most}"),
                (false, None) => String::new(),
            };
            let stated =
                format!("\"capabilities\":{{\"urn:ietf:params:jmap:core\":{{{stated}}}}},");
            return Ok(format!(
                "{{{stated}\"username\":\"me\",\"accounts\":{{{account}:{{\"name\":\"\",\"isPersonal\":true,\
                 \"isReadOnly\":false,\"accountCapabilities\":{{}}}}}},\
                 \"primaryAccounts\":{{\"urn:ietf:params:jmap:mail\":{account}}},\
                 \"apiUrl\":\"{API}\",\"downloadUrl\":\"https://old.test/jmap/download/\
                 {{accountId}}/{{blobId}}/{{name}}?type={{type}}\"}}"
            )
            .into_bytes());
        }
        if let Some(rest) = ask.url.strip_prefix("https://old.test/jmap/download/one/") {
            let blob = rest.strip_suffix("/message.eml?type=message%2Frfc822");
            let id = blob.unwrap().strip_prefix("b-").unwrap();
            let mail = self.mail.iter().find(|mail| mail.id == id);
            let mail = mail.ok_or(Error::Gone)?;
            return mail.breaks.map_or(Ok(mail.bytes.clone()), Err);
        }
        assert_eq!(ask.url, API);
        let request = std::str::from_utf8(ask.body.unwrap()).unwrap();
        let request = td_json::parse(request).unwrap();
        if self.single && !request["methodCalls"][1].is_null() {
            return Err(refused(outbound_http::Error::Status(400)));
        }
        let first = &request["methodCalls"][0];
        assert_eq!(first[1]["accountId"], json!(self.account.as_str()));
        if self.errs.0 > 0 && first[0] == json!(self.errs.2) {
            self.errs.0 -= 1;
            let error = json!({"type": self.errs.1});
            let answer = json!({"methodResponses": [["error", error, "g"]]});
            return Ok(answer.to_string().into_bytes());
        }
        const REFUSED: &str = "[\"error\",{\"type\":\"requestTooLarge\"},\"g\"]";
        if first[0] == json!("Mailbox/query") {
            self.folders.retain(|one| {
                let gone = self.gone.as_ref();
                !gone.is_some_and(|(at, id)| *at == self.asked && one["id"] == json!(id.as_str()))
            });
            let number = |name: &str| first[1][name].as_u64().unwrap() as usize;
            let some = self.folders.iter().skip(number("position"));
            let some: Vec<_> = some.take(number("limit")).cloned().collect();
            let ids: Vec<_> = some.iter().map(|one| one["id"].clone()).collect();
            let query = json!(["Mailbox/query", {"accountId": self.account.as_str(),
                "ids": ids, "queryState": format!("s{}", self.folders.len())}, "q"]);
            let get = json!(["Mailbox/get", {"accountId": self.account.as_str(),
                "state": "s", "list": some.clone()}, "g"]);
            let get = match some.len() > self.objects {
                true => REFUSED.into(),
                false => get.to_string(),
            };
            return Ok(format!("{{\"methodResponses\":[{query},{get}]}}").into_bytes());
        }
        if first[0] == json!("Mailbox/get") {
            self.lists += 1;
            assert_eq!(first[1]["ids"], Json::Null);
            if self.folders.len() > self.objects {
                return Ok(format!("{{\"methodResponses\":[{REFUSED}]}}").into_bytes());
            }
            return Ok(json!({"methodResponses": [["Mailbox/get", {
                "accountId": self.account.as_str(), "state": "s",
                "list": self.folders.clone(), "notFound": []
            }, "g"]]})
            .to_string()
            .into_bytes());
        }
        let counts = first[0] == json!("Email/get") || !first[1]["calculateTotal"].is_null();
        if counts && self.uncounted.0 > 0 && first[0] == json!(self.uncounted.1) {
            self.uncounted.0 -= 1;
            return Err(Error::Fails);
        }
        if first[0] == json!("Email/get") {
            let asked = first[1]["ids"].as_array().unwrap();
            assert!(!asked.is_empty());
            if asked.len() > self.objects {
                self.refusals += 1;
                return Ok(format!("{{\"methodResponses\":[{REFUSED}]}}").into_bytes());
            }
            let is_there = |id: &&Json| {
                self.mail.iter().any(|one| {
                    let wrong = one.wrong.iter().find(|(field, _)| *field == "id");
                    let own = Text(&one.id).to_string();
                    wrong.map_or(&own, |(_, said)| said) == &id.to_string()
                })
            };
            let list = asked.iter().filter(is_there);
            let list: Vec<_> = list.map(|id| json!({"id": id.clone()})).collect();
            let gone = asked.iter().filter(|id| !self.mute && !is_there(id));
            let gone: Vec<_> = gone.cloned().collect();
            return Ok(json!({"methodResponses": [["Email/get", {
                "accountId": self.account.as_str(), "state": "s", "list": list,
                "notFound": gone
            }, "g"]]})
            .to_string()
            .into_bytes());
        }
        assert_eq!(first[0], json!("Email/query"));
        let after = first[1]["filter"]["after"].as_str();
        let after = after.map_or(i64::MIN, |date| time(date).unwrap());
        let undated = self.undated;
        let place = |one: &Mail| match one.is_dated() {
            true => Ordering::Equal,
            false => undated,
        };
        self.mail
            .sort_by(|a, b| (place(a), a.received, &a.id).cmp(&(place(b), b.received, &b.id)));
        let is_in = |one: &&Mail| match one.is_dated() {
            true => one.received >= after,
            false => self.lets_in || after == i64::MIN,
        };
        let asked = self.asked;
        let is_shown = |one: &&Mail| {
            let mut hidden = self.hidden.iter();
            !hidden.any(|(id, until)| *id == one.id && asked < *until)
        };
        let listed = self.mail.iter().filter(is_in);
        let all = listed.clone().count().to_string();
        let position = first[1]["position"].as_u64().unwrap();
        let listed: Vec<_> = listed
            .filter(is_shown)
            .skip(position as usize)
            .take(self.most.min(first[1]["limit"].as_u64().unwrap() as usize))
            .collect();
        let ids: Vec<_> = listed.iter().map(|one| Text(&one.id).to_string()).collect();
        let total = match first[1]["calculateTotal"] == json!(true) {
            true => format!("\"total\":{},", self.total.unwrap_or(&all)),
            false => String::new(),
        };
        let ids = ids.join(",");
        let query =
            format!("{{\"accountId\":\"one\",{total}\"position\":{position},\"ids\":[{ids}]}}");
        if request["methodCalls"][1].is_null() {
            let answer = format!("{{\"methodResponses\":[[\"Email/query\",{query},\"q\"]]}}");
            return Ok(answer.into_bytes());
        }
        if listed.len() > self.objects {
            self.refusals += 1;
            let query = format!("[\"Email/query\",{query},\"q\"]");
            return Ok(format!("{{\"methodResponses\":[{query},{REFUSED}]}}").into_bytes());
        }
        let all: Vec<_> = listed
            .iter()
            .filter(|one| !self.vanish.contains(&one.id))
            .map(|one| {
                let usual = [
                    ("id", Text(&one.id).to_string()),
                    ("blobId", format!("\"b-{}\"", one.id)),
                    ("threadId", Text(&one.thread).to_string()),
                    ("mailboxIds", set(&one.folders)),
                    ("keywords", set(&one.keywords)),
                    ("size", one.bytes.len().to_string()),
                    ("receivedAt", format!("\"{}\"", date(one.received))),
                ];
                let said = usual.iter().map(|(field, usual)| {
                    let wrong = one.wrong.iter().find(|(wrong, _)| wrong == field);
                    let value = wrong.map_or(usual, |(_, value)| value);
                    format!("\"{field}\":{value}")
                });
                format!("{{{}}}", said.collect::<Vec<_>>().join(","))
            })
            .collect();
        let gone = std::mem::take(&mut self.vanish);
        let answer = format!(
            "{{\"methodResponses\":[[\"Email/query\",{query},\"q\"],\
             [\"Email/get\",{{\"accountId\":\"one\",\"list\":[{}]}},\"g\"]]}}",
            all.join(",")
        );
        self.mail.retain(|one| !gone.contains(&one.id));
        Ok(answer.into_bytes())
    }
}

impl Remote for &RefCell<Fake> {
    fn ask(
        &mut self,
        ask: Ask<'_>,
        take: &mut dyn FnMut(&[u8]) -> Result<(), outbound_http::Error>,
    ) -> Result<(), Error> {
        let answer = self.borrow_mut().say(ask)?;
        for part in answer.chunks(7) {
            take(part).map_err(refused)?;
        }
        Ok(())
    }
}

fn budget() -> Budget {
    Budget::new(64 << 20).unwrap()
}

/// The ids on each page.
fn pages(fake: &RefCell<Fake>, limit: usize) -> Result<Vec<Vec<String>>, Error> {
    let budget = budget();
    let mut room = Room::new(&budget)?;
    let mut source = Source::open(fake, SESSION, &mut room)?;
    let (mut mark, mut pages) = (Mark::default(), Vec::new());
    loop {
        let (page, next) = source.page(mark, limit, &mut room)?;
        let Some(next) = next else {
            return Ok(pages);
        };
        pages.push(page.iter().map(|one| one.id.into()).collect());
        mark = next;
    }
}

/// What the account says when `said` comes instead of its page.
fn told(said: &str) -> Option<Error> {
    let fake = RefCell::new(Fake::default());
    let budget = budget();
    let mut room = Room::new(&budget).unwrap();
    let mut source = Source::open(&fake, SESSION, &mut room).unwrap();
    fake.borrow_mut().says = Some(said.into());
    source.page(Mark::default(), 4, &mut room).err()
}

#[test]
fn the_list_shows_every_message_once_however_many_came_in_one_second() {
    let mut mail: Vec<_> = (0..23)
        .map(|n| self::mail(&format!("m{n:02}"), 5000 + n))
        .collect();
    mail.push(self::mail("before", -1));
    mail.push(self::mail("later", 7999));
    mail.push(self::mail("last", 253_402_300_799_999));
    let fake = RefCell::new(Fake {
        mail,
        ..Fake::default()
    });
    for limit in [1, 2, 7, 26, 256] {
        let pages = pages(&fake, limit).unwrap();
        assert!(pages.iter().all(|page| page.len() <= limit));
        let all: Vec<_> = pages.concat();
        let expected: Vec<_> = fake
            .borrow()
            .mail
            .iter()
            .map(|one| one.id.clone())
            .collect();
        assert_eq!(all, expected, "{limit}");
    }
}

/// Nobody says where the messages without a time are in the list, nor
/// whether a filter by time lets them in.
#[test]
fn the_list_shows_every_message_once_whatever_times_they_have() {
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut any = |below: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 33) as usize % below
    };
    let (mut lost, mut moved) = (Vec::new(), Vec::new());
    for case in 0..600 {
        // Few seconds, some of them before 1970, so that many are the same.
        let count = if case % 10 == 0 { any(300) } else { any(12) };
        let mut all = Vec::new();
        for n in 0..count {
            let mut one = mail(&format!("m{n:03}"), (any(9) * 700) as i64 - 2_800);
            if any(3) == 0 {
                let wrong = ["null", "\"soon\"", "7"][any(3)];
                one.wrong.push(("receivedAt", wrong.into()));
            }
            all.push(one);
        }
        let fake = RefCell::new(Fake {
            mail: all,
            undated: [Ordering::Less, Ordering::Equal, Ordering::Greater][any(3)],
            lets_in: any(2) == 0,
            most: 1 + any(300),
            ..Fake::default()
        });
        let limit = [1, 2, 5, 64, 1 + any(256)][any(5)];
        let shown = pages(&fake, limit).unwrap().concat();
        let mail = &fake.borrow().mail;
        let expected: Vec<_> = mail.iter().map(|one| one.id.clone()).collect();
        if expected.iter().any(|id| !shown.contains(id)) {
            lost.push(case);
        } else if shown != expected {
            moved.push(case);
        }
    }
    assert!(lost.is_empty() && moved.is_empty(), "{lost:?} {moved:?}");
}

#[test]
fn a_page_whose_messages_all_went_is_not_the_end() {
    let fake = RefCell::new(Fake {
        mail: (0..5).map(|n| self::mail(&format!("m{n}"), 5000)).collect(),
        vanish: vec!["m0".into(), "m1".into()],
        ..Fake::default()
    });
    // What moved up past the mark may be left for the next pass.
    let listed = pages(&fake, 2).unwrap();
    assert_eq!(listed, [vec![], vec!["m4"]]);
    let listed = pages(&fake, 2).unwrap();
    assert_eq!(listed, [vec!["m2", "m3"], vec!["m4"]]);
}

#[test]
fn a_message_is_what_the_list_and_its_bytes_say() {
    let mut one = mail("a/b?", 1_700_000_000_123);
    one.folders = vec!["zz".into(), "in".into()];
    one.keywords = vec!["a:b/c'".into(), "$flagged".into()];
    let fake = RefCell::new(Fake {
        mail: vec![one],
        ..Fake::default()
    });
    let budget = budget();
    let mut room = Room::new(&budget).unwrap();
    let mut source = Source::open(&fake, SESSION, &mut room).unwrap();
    assert_eq!(source.account(), "one");
    let (page, _) = source.page(Mark::default(), PAGE, &mut room).unwrap();
    let [message] = &page[..] else {
        panic!("one message");
    };
    assert_eq!(message.id, "a/b?");
    assert_eq!(message.received, 1_700_000_000_123);
    assert_eq!(message.folders().collect::<Vec<_>>(), ["in", "zz"]);
    let keywords: Vec<_> = message.keywords().collect();
    assert_eq!(keywords, ["$flagged", "a:b/c'"]);
    // Its address is one, whatever the id has in it.
    let message = Message {
        blob: "b/?#",
        ..*message
    };
    let size = message.size.unwrap();
    fake.borrow_mut().says = Some("x".repeat(size));
    assert_eq!(source.body(&message, &budget).unwrap().len(), size);
}

#[test]
fn a_message_without_a_time_has_that_of_the_one_listed_before_it() {
    let undated = |id: &str, received| Mail {
        wrong: vec![("receivedAt", "null".into())],
        ..mail(id, received)
    };
    let fake = RefCell::new(Fake {
        mail: vec![
            undated("a", 0),
            mail("b", 1_500),
            undated("c", 2_000),
            undated("d", 2_100),
            mail("e", 3_000),
            undated("f", 9_000),
        ],
        ..Fake::default()
    });
    for limit in [1, 2, 6] {
        let budget = budget();
        let mut room = Room::new(&budget).unwrap();
        let mut source = Source::open(&fake, SESSION, &mut room).unwrap();
        let mut mark = Some(Mark::default());
        let mut all = Vec::new();
        while let Some(at) = mark {
            let (page, next) = source.page(at, limit, &mut room).unwrap();
            all.extend(page.iter().map(|one| (one.id.to_owned(), one.received)));
            mark = next;
        }
        all.dedup();
        let ids: Vec<_> = all.iter().map(|(id, _)| &**id).collect();
        assert_eq!(ids, ["a", "b", "c", "d", "e", "f"], "{limit}");
        let seconds: Vec<_> = all.iter().map(|(_, at)| at / 1000).collect();
        assert_eq!(seconds, [0, 1, 1, 1, 3, 3], "{limit}");
    }
}

/// A server that does not give all folders at once is asked for some after
/// the others, and once more if the list was another one meanwhile.
#[test]
fn folders_come_in_parts_from_a_server_that_gives_few_at_once() {
    let name = |n: usize| format!("f{n}");
    let some = |count: usize, objects| Fake {
        folders: (0..count)
            .map(|n| folder(&name(n), "Name", (n > 0).then_some("f0"), None))
            .collect(),
        objects,
        ..Fake::default()
    };
    let ask_in = |budget: Budget, fake: Fake| -> Result<Vec<String>, Error> {
        let fake = RefCell::new(fake);
        let mut room = Room::new(&budget).unwrap();
        let mut source = Source::open(&fake, SESSION, &mut room).unwrap();
        let folders = source.folders(&mut room)?;
        let ids = folders.iter().map(|one| {
            assert_eq!((one.name, one.order, one.role), ("Name", 3, None));
            assert_eq!(one.parent.is_some(), one.id != "f0");
            one.id.to_owned()
        });
        Ok(ids.collect())
    };
    let ask = |fake| ask_in(budget(), fake);
    let all = |count| Ok((0..count).map(name).collect::<Vec<_>>());
    // Wherever the memory ends, none comes twice.
    let mut ends = [0, 0];
    for bytes in (20 << 10..200 << 10).step_by(251) {
        let mut fake = some(300, 100);
        fake.stated = Some("100");
        let said = ask_in(Budget::new(bytes).unwrap(), fake);
        ends[usize::from(said.is_ok())] += 1;
        assert!(
            said == all(300) || said == Err(Error::Capacity),
            "{bytes} {said:?}"
        );
    }
    assert!(ends.iter().all(|ends| *ends > 5), "{ends:?}");
    for (count, objects) in [
        (0, 1),
        (7, 7),
        (7, 6),
        (7, 3),
        (7, 1),
        (600, 256),
        (600, 100),
    ] {
        assert_eq!(ask(some(count, objects)), all(count), "{count} {objects}");
    }
    // The session, all at once, and then the first parts of 6, 3 and 3.
    for (at, gone) in [(3, 0), (4, 1), (5, 11), (5, 0)] {
        let mut fake = some(12, 6);
        fake.stated = Some("6");
        fake.gone = Some((at, name(gone)));
        let left: Vec<_> = (0..12).filter(|n| *n != gone).map(name).collect();
        assert_eq!(ask(fake), Ok(left), "{at} {gone}");
    }
    // One whose list is another one each time is asked again later.
    let budget = budget();
    let mut room = Room::new(&budget).unwrap();
    let fake = RefCell::new(some(12, 6));
    let mut source = Source::open(Restless(&fake), SESSION, &mut room).unwrap();
    let said = source.folders(&mut room).map(|_| ());
    assert_eq!(said, Err(Error::Fails));
}

/// Its list of folders has another state each time.
struct Restless<'a>(&'a RefCell<Fake>);
impl Remote for Restless<'_> {
    fn ask(
        &mut self,
        ask: Ask<'_>,
        take: &mut dyn FnMut(&[u8]) -> Result<(), outbound_http::Error>,
    ) -> Result<(), Error> {
        let answer = self.0.borrow_mut().say(ask)?;
        let answer = String::from_utf8(answer).unwrap();
        let state = format!("\"s{}\"", self.0.borrow().asked);
        let answer = answer.replace("\"s12\"", &state);
        take(answer.as_bytes()).map_err(refused)
    }
}

#[test]
fn an_id_that_fits_in_no_request_is_not_asked_about() {
    let fake = RefCell::new(Fake {
        mail: vec![mail("m1", 1)],
        ..Fake::default()
    });
    let budget = budget();
    let mut room = Room::new(&budget).unwrap();
    let mut source = Source::open(&fake, SESSION, &mut room).unwrap();
    let long = "m".repeat(NAMED);
    let asked = fake.borrow().asked;
    for ids in [&[][..], &[&*long], &[&long, "m1"]] {
        let found = source.find(ids, &mut room);
        assert_eq!(found.err(), Some(Error::Answer("message")));
    }
    assert_eq!(fake.borrow().asked, asked);
    let found = source.find(&["m1", &long], &mut room).unwrap();
    assert_eq!(*found, [Is::There]);
}

/// Only an id that the other server names so is gone.
#[test]
fn an_id_is_gone_only_if_the_other_server_says_so() {
    let fake = RefCell::new(Fake {
        mail: vec![mail("m1", 1)],
        ..Fake::default()
    });
    let budget = budget();
    let mut room = Room::new(&budget).unwrap();
    let mut source = Source::open(&fake, SESSION, &mut room).unwrap();
    for (mute, is) in [(false, Is::Gone), (true, Is::Unsaid)] {
        fake.borrow_mut().mute = mute;
        let found = source.find(&["m0", "m1", "m2"], &mut room).unwrap();
        assert_eq!(*found, [is, Is::There, is]);
    }
}

/// JMAP says with the same status that a request is none and that there are
/// too many at once, which passes.
#[test]
fn a_refused_request_is_repeated_for_a_while() {
    /// Refuses this many calls, and counts how often it is waited for.
    struct Refuses<'a>(&'a RefCell<Fake>, usize, &'a Cell<usize>);
    impl Remote for Refuses<'_> {
        fn ask(
            &mut self,
            ask: Ask<'_>,
            take: &mut dyn FnMut(&[u8]) -> Result<(), outbound_http::Error>,
        ) -> Result<(), Error> {
            if ask.body.is_some() && self.1 > 0 {
                self.1 -= 1;
                return Err(refused(outbound_http::Error::Status(400)));
            }
            (&mut self.0).ask(ask, take)
        }
        fn wait(&mut self) -> Result<(), Error> {
            self.2.set(self.2.get() + 1);
            Ok(())
        }
    }
    for (refusals, total) in [
        (0, Ok(Some(1))),
        (REFUSALS, Ok(Some(1))),
        (REFUSALS + 1, Err(Error::Answer("request"))),
    ] {
        let fake = RefCell::new(Fake {
            mail: vec![mail("m1", 1)],
            ..Fake::default()
        });
        let waits = Cell::new(0);
        let budget = budget();
        let mut room = Room::new(&budget).unwrap();
        let remote = Refuses(&fake, refusals, &waits);
        let mut source = Source::open(remote, SESSION, &mut room).unwrap();
        assert_eq!(source.total(&mut room), total, "{refusals}");
        assert_eq!(waits.get(), refusals.min(REFUSALS));
    }
}

/// A server that was away and answers again is waited for as little as at
/// first, whatever it answers.
#[test]
fn every_answer_ends_a_pause() {
    struct Told<'a>(&'a RefCell<Fake>, &'a RefCell<usize>);
    impl Remote for Told<'_> {
        fn ask(
            &mut self,
            ask: Ask<'_>,
            take: &mut dyn FnMut(&[u8]) -> Result<(), outbound_http::Error>,
        ) -> Result<(), Error> {
            (&mut self.0).ask(ask, take)
        }
        fn answered(&mut self) {
            *self.1.borrow_mut() += 1;
        }
    }
    let fake = RefCell::new(Fake {
        mail: vec![mail("a", 0)],
        ..Fake::default()
    });
    let told = RefCell::new(0);
    let budget = budget();
    let mut room = Room::new(&budget).unwrap();
    let mut source = Source::open(Told(&fake, &told), SESSION, &mut room).unwrap();
    let mut before = *told.borrow();
    let (_, next) = source.page(Mark::default(), PAGE, &mut room).unwrap();
    assert!(*told.borrow() > before);
    before = *told.borrow();
    // Nothing is listed any more.
    assert_eq!(source.page(next.unwrap(), PAGE, &mut room).unwrap().1, None);
    assert!(*told.borrow() > before);
    before = *told.borrow();
    assert!(source.is_well());
    assert!(*told.borrow() > before);
}

/// The length in the list is only a hint, but bytes that differ from it are
/// asked for twice. Without one, once is enough.
#[test]
fn a_message_has_the_bytes_that_come_whatever_the_list_says() {
    let fake = RefCell::new(Fake {
        mail: vec![mail("a", 0)],
        ..Fake::default()
    });
    let budget = Budget::new(2 * MESSAGE).unwrap();
    let mut room = Room::new(&budget).unwrap();
    let mut source = Source::open(&fake, SESSION, &mut room).unwrap();
    let (page, _) = source.page(Mark::default(), PAGE, &mut room).unwrap();
    let real = fake.borrow().mail[0].bytes.clone();
    for (size, asks) in [
        (Some(real.len()), 1),
        (Some(real.len() - 1), 2),
        (Some(real.len() + 1), 2),
        (Some(0), 2),
        (Some(MESSAGE + 1), 2),
        (None, 1),
    ] {
        let message = Message { size, ..page[0] };
        let asked = fake.borrow().asked;
        let bytes = source.body(&message, &budget).unwrap();
        assert_eq!(&bytes[..], &real[..], "{size:?}");
        assert_eq!(fake.borrow().asked, asked + asks, "{size:?}");
    }
    // An answer that broke off once is not what counts.
    fake.borrow_mut().says = Some("Subj".into());
    assert_eq!(&source.body(&page[0], &budget).unwrap()[..], &real[..]);
    // Longer ones do not fit here, and there is nothing in an empty one.
    fake.borrow_mut().mail[0].bytes = vec![b'x'; MESSAGE];
    let bytes = source.body(&page[0], &budget).unwrap();
    assert_eq!(bytes.len(), MESSAGE);
    drop(bytes);
    fake.borrow_mut().mail[0].bytes.push(b'x');
    let refused = source.body(&page[0], &budget).err();
    assert_eq!(refused, Some(Error::Answer("length")));
    fake.borrow_mut().mail[0].bytes.clear();
    let refused = source.body(&page[0], &budget).err();
    assert_eq!(refused, Some(Error::Answer("nothing")));
}

#[test]
fn a_message_is_taken_without_what_is_wrong_with_it() {
    let less = |field: &'static str, value: &str| -> Vec<String> {
        let fake = RefCell::new(Fake {
            mail: vec![
                mail("before", 7_500),
                Mail {
                    wrong: vec![(field, value.into())],
                    ..mail("m", 9_000)
                },
            ],
            ..Fake::default()
        });
        let budget = budget();
        let mut room = Room::new(&budget).unwrap();
        let mut source = Source::open(&fake, SESSION, &mut room).unwrap();
        let mark = Mark {
            position: 1,
            received: 7_500,
        };
        let (page, next) = source.page(mark, PAGE, &mut room).unwrap();
        let [message] = &page[..] else {
            panic!("one message");
        };
        assert_eq!(message.id, "m", "{field} {value}");
        assert!(message.keywords().all(is_keyword), "{field} {value}");
        let less = message.less(|id| id == "in");
        let less = less.map(|less| format!("{less:?}")).collect();
        // The list goes on behind it, whatever its time is.
        drop(page);
        let mut next = next;
        for _ in 0..2 {
            next = next.and_then(|mark| source.page(mark, PAGE, &mut room).unwrap().1);
        }
        assert_eq!(next, None, "{field} {value}");
        less
    };
    assert!(less("size", "5").is_empty());
    let long = format!("\"{}\"", "x".repeat(256));
    for (field, value, expected) in [
        ("keywords", "null", "Flags"),
        ("keywords", "[\"$seen\"]", "Flags"),
        ("keywords", "{\"Seen\":true}", "Flag(\"Seen\")"),
        ("keywords", "{\"a b\":true,\"c\":true}", "Flag(\"a b\")"),
        ("mailboxIds", "[\"in\"]", "Folders"),
        ("mailboxIds", "{\"in\":false}", "Folders"),
        ("mailboxIds", "{\"in\":true,\"x\":true}", "Folder(\"x\")"),
        ("mailboxIds", "{\"in\":true,\"\":true}", "Folder(\"\")"),
        ("threadId", "[]", "Thread"),
        ("threadId", long.as_str(), "Thread"),
        ("receivedAt", "\"2024-13-01T00:00:00Z\"", "Time"),
        ("receivedAt", "\"2024-01-01T00:00:00+01:00\"", "Time"),
        ("receivedAt", "\"2024-01-01T00:00:00.Z\"", "Time"),
        ("receivedAt", "\"now\"", "Time"),
        ("receivedAt", "5", "Time"),
    ] {
        assert_eq!(less(field, value), [expected], "{field} {value}");
    }
    // The length is only a hint.
    for value in ["-1", "1.5", "99999999999999999999999", "null"] {
        assert!(less("size", value).is_empty(), "{value}");
    }
}

#[test]
fn the_state_of_a_message_changes_with_its_flags_and_folders() {
    let state = |folders: &[&str], keywords: &[&str]| {
        let mut one = mail("m", 0);
        one.folders = folders.iter().map(|one| one.to_string()).collect();
        one.keywords = keywords.iter().map(|one| one.to_string()).collect();
        let fake = RefCell::new(Fake {
            mail: vec![one],
            ..Fake::default()
        });
        let budget = budget();
        let mut room = Room::new(&budget).unwrap();
        let mut source = Source::open(&fake, SESSION, &mut room).unwrap();
        let (page, _) = source.page(Mark::default(), PAGE, &mut room).unwrap();
        assert_eq!(page[0].folders().count(), folders.len());
        let folders: Vec<_> = page[0].folders().map(|id| [id.as_bytes()[0]; 16]).collect();
        let [state, part] =
            [false, true].map(|more| message_state(&folders, page[0].keywords(), more).unwrap());
        assert_ne!(state, part);
        assert_eq!([&state, &part].map(lacks_more), [false, true]);
        assert!(is_noted(&state, &state) && is_noted(&part, &state));
        state
    };
    let one = state(&["a", "b"], &["c"]);
    assert_eq!(state(&["b", "a"], &["c"]), one);
    assert!(!is_noted(&state(&["a", "b"], &["d"]), &one));
    for (folders, keywords) in [
        (&["a", "b"][..], &["d"][..]),
        (&["a", "b"], &[]),
        (&["a"], &["b", "c"]),
        (&["a", "b", "c"], &[]),
    ] {
        assert_ne!(state(folders, keywords), one);
    }
}

#[test]
fn folders_come_all_at_once_with_all_that_is_copied() {
    let mut folders: Vec<_> = (0..300)
        .map(|n| folder(&format!("f{n}"), "Work", Some("in"), None))
        .collect();
    folders.push(folder("in", "Inbox", None, Some("inbox")));
    let fake = RefCell::new(Fake {
        folders,
        ..Fake::default()
    });
    let budget = budget();
    let mut room = Room::new(&budget).unwrap();
    let mut source = Source::open(&fake, SESSION, &mut room).unwrap();
    let folders = source.folders(&mut room).unwrap();
    let all: Vec<_> = folders.iter().collect();
    assert_eq!(all.len(), 301);
    let inbox = Folder {
        id: "in",
        name: "Inbox",
        parent: None,
        role: Some("inbox"),
        order: 3,
        subscribed: true,
        less: FolderLess::default(),
    };
    assert_eq!(all[300], inbox);
    assert_eq!(all[7].parent, Some("in"));
}

#[test]
fn a_folder_that_is_another_way_has_another_state() {
    let role = Some("inbox");
    let state = folder_state("Inbox", None, role, 3, true).unwrap();
    for other in [
        folder_state("Inbo", None, role, 3, true),
        folder_state("Inbox", Some(&[0; 16]), role, 3, true),
        folder_state("Inbox", None, None, 3, true),
        folder_state("Inbox", None, role, 4, true),
        folder_state("Inbox", None, role, 3, false),
    ] {
        assert_ne!(other.unwrap(), state);
    }
}

/// What is asked for reading an answer goes by its values, not by what its
/// texts are full of.
#[test]
fn what_is_in_a_text_takes_no_room_for_values() {
    for (text, places) in [
        (r#"{"a":[1,2]}"#, 4),
        (r#"{",,,[{::":"\",,\\"}"#, 2),
        (r#"["\\",":"]"#, 2),
        ("", 0),
    ] {
        assert_eq!(marks(text.as_bytes()), places, "{text}");
    }
}

#[test]
fn a_folder_is_taken_without_what_is_wrong_with_it() {
    let long = "x".repeat(65);
    let far = "y".repeat(256);
    let usual = || folder("a", "A", Some("in"), Some("sent"));
    let clean = Folder {
        id: "a",
        name: "A",
        parent: Some("in"),
        role: Some("sent"),
        order: 3,
        subscribed: true,
        less: FolderLess::default(),
    };
    let without = |role, order, parent| FolderLess {
        role,
        order,
        parent,
    };
    let last = (1 << 31) - 1;
    let role = |said, less| {
        let less = without(Some(less), false, false);
        let role = None;
        (
            "role",
            said,
            Folder {
                role,
                less,
                ..clean
            },
        )
    };
    let order = |said, order, wrong| {
        let less = without(None, wrong, false);
        let one = Folder {
            order,
            less,
            ..clean
        };
        ("sortOrder", said, one)
    };
    let parent = |said| {
        let less = without(None, false, true);
        let one = Folder {
            parent: None,
            less,
            ..clean
        };
        ("parentId", said, one)
    };
    for (field, said, expected) in [
        role(json!("Inbox"), "Inbox"),
        role(json!("all_mail"), "all_mail"),
        role(json!(""), ""),
        role(json!(7), ""),
        role(json!(long.as_str()), &long),
        order(json!(0), 0, false),
        order(json!(last), last, false),
        order(json!(1u64 << 31), last, true),
        order(json!(u64::from(u32::MAX)), last, true),
        order(json!(-1), last, true),
        order(json!("3"), last, true),
        parent(json!(7)),
        parent(json!("")),
        parent(json!(far.as_str())),
        ("name", json!(7), Folder { name: "", ..clean }),
        ("id", json!(far.as_str()), Folder { id: "", ..clean }),
        (
            "isSubscribed",
            json!("yes"),
            Folder {
                subscribed: false,
                ..clean
            },
        ),
    ] {
        let mut one = usual();
        let what = format!("{field} {said:?}");
        one.insert(field, said);
        let fake = RefCell::new(Fake {
            folders: vec![one],
            ..Fake::default()
        });
        let budget = budget();
        let mut room = Room::new(&budget).unwrap();
        let mut source = Source::open(&fake, SESSION, &mut room).unwrap();
        let folders = source.folders(&mut room).unwrap();
        let all: Vec<_> = folders.iter().collect();
        assert_eq!(all, [expected], "{what}");
    }
}

#[test]
fn what_no_server_says_is_refused_and_says_about_what() {
    let page =
        |query: &str, get: &str| format!("{{\"methodResponses\":[[{query},\"q\"],[{get},\"g\"]]}}");
    let listed = "\"Email/query\",{\"accountId\":\"one\",\"ids\":[\"m\"]}";
    let got = |message: &str| {
        let get = format!("\"Email/get\",{{\"accountId\":\"one\",\"list\":[{message}]}}");
        page(listed, &get)
    };
    let with = |field: &str, value: &str| {
        let all = [
            ("id", "\"m\""),
            ("blobId", "\"b\""),
            ("threadId", "\"t\""),
            ("mailboxIds", "{\"in\":true}"),
            ("keywords", "{}"),
            ("size", "5"),
            ("receivedAt", "\"2024-01-01T00:00:00Z\""),
        ];
        let one = |(name, usual): &(&str, &str)| {
            let value = if *name == field { value } else { usual };
            format!("\"{name}\":{value}")
        };
        let all: Vec<_> = all.iter().map(one).collect();
        got(&format!("{{{}}}", all.join(",")))
    };
    assert_eq!(told(&with("", "")), None);
    let long = format!("\"{}\"", "x".repeat(256));
    for (field, value) in [
        ("id", "\"\""),
        ("id", "7"),
        ("id", long.as_str()),
        ("blobId", "null"),
        ("blobId", long.as_str()),
    ] {
        let refused = told(&with(field, value));
        assert_eq!(refused, Some(Error::Answer("message")), "{field} {value}");
    }
    let get = "\"Email/get\",{\"accountId\":\"one\",\"list\":[]}";
    for (said, error) in [
        (String::new(), Error::Answer("json")),
        ("[".repeat(100), Error::Answer("json")),
        ("7".into(), Error::Answer("jmap")),
        (page(get, listed), Error::Answer("jmap")),
        (
            page(&listed.replace("one", "two"), get),
            Error::Answer("jmap"),
        ),
        (
            page(&listed.replace("[\"m\"]", "7"), get),
            Error::Answer("list"),
        ),
        (
            page(listed, "\"error\",{\"type\":\"serverFail\"}"),
            Error::Fails,
        ),
        (
            page(listed, "\"error\",{\"type\":\"serverUnavailable\"}"),
            Error::Away,
        ),
        (
            page(listed, "\"error\",{\"type\":\"tooLong\"}"),
            Error::Answer("jmap-error"),
        ),
        (" ".repeat(ANSWER + 1), Error::Answer("length")),
    ] {
        let start: String = said.chars().take(60).collect();
        assert_eq!(told(&said), Some(error), "{start}");
    }
}

#[test]
fn a_server_without_a_mail_account_or_with_strange_addresses_is_refused() {
    let budget = budget();
    for said in [
        "{}",
        "{\"primaryAccounts\":{},\"apiUrl\":\"a\",\"downloadUrl\":\"d\"}",
        "{\"primaryAccounts\":{\"urn:ietf:params:jmap:mail\":\"\"},\"apiUrl\":\"a\",\
          \"downloadUrl\":\"d\"}",
        "{\"primaryAccounts\":{\"urn:ietf:params:jmap:mail\":\"one\"},\"apiUrl\":\"a\"}",
    ] {
        let fake = RefCell::new(Fake {
            says: Some(said.into()),
            ..Fake::default()
        });
        let mut room = Room::new(&budget).unwrap();
        let refused = Source::open(&fake, SESSION, &mut room).err();
        assert_eq!(refused, Some(Error::Answer("session")), "{said}");
    }
    // An address that a message could make too long, or that asks for what
    // is not known, is told at once and not by each message.
    let many = "{blobId}".repeat(11);
    for (download, good) in [
        ("https://old.test/{accountId}/{blobId}", true),
        ("https://old.test/{accountId}/{digest}", false),
        ("https://old.test/{blobId", false),
        (many.as_str(), false),
    ] {
        let fake = RefCell::new(Fake {
            says: Some(format!(
                "{{\"primaryAccounts\":{{\"urn:ietf:params:jmap:mail\":\"one\"}},\
                 \"apiUrl\":\"a\",\"downloadUrl\":\"{download}\"}}"
            )),
            ..Fake::default()
        });
        let mut room = Room::new(&budget).unwrap();
        let refused = Source::open(&fake, SESSION, &mut room).err();
        let expected = (!good).then_some(Error::Answer("address"));
        assert_eq!(refused, expected, "{download}");
    }
}

#[test]
fn a_message_is_known_by_the_first_id_that_it_gives_itself() {
    let end = Instant::now() + Duration::from_secs(60);
    let id = |bytes: &[u8]| {
        let mut room = [0; MAX_ANCHOR_BYTES];
        message_id(bytes, end, &mut room).map(str::to_owned)
    };
    let long = format!("Message-ID: <{}@a>\r\n\r\n", "x".repeat(1003));
    let far = format!("X: {}\r\nMessage-ID: <a@b>\r\n\r\n", "x".repeat(5000));
    for (bytes, expected) in [
        (
            "Subject: a\r\nMessage-ID:\r\n <a@b>\r\n\r\nText",
            Some("a@b"),
        ),
        (
            "message-id: <a@b>\r\nMessage-ID: <c@d>\r\n\r\n",
            Some("a@b"),
        ),
        ("Message-ID: <a@b>\r\n", Some("a@b")),
        (far.as_str(), Some("a@b")),
        ("Subject: a\r\n\r\nMessage-ID: <a@b>\r\n", None),
        ("Message-ID: none\r\n\r\n", None),
        (long.as_str(), None),
        ("", None),
        ("no header at all", None),
    ] {
        let start: String = bytes.chars().take(40).collect();
        assert_eq!(id(bytes.as_bytes()).as_deref(), expected, "{start}");
    }
    assert_eq!(id(&[0xff; 5000]), None);
}

#[test]
fn an_answer_that_breaks_off_is_asked_for_again() {
    struct Breaks<'a>(&'a RefCell<Fake>, usize);
    impl Remote for Breaks<'_> {
        fn ask(
            &mut self,
            ask: Ask<'_>,
            take: &mut dyn FnMut(&[u8]) -> Result<(), outbound_http::Error>,
        ) -> Result<(), Error> {
            if self.1.is_multiple_of(2) {
                return self.0.ask(ask, take);
            }
            take(b"[1").map_err(refused)?;
            Err(Error::Away)
        }
        fn wait(&mut self) -> Result<(), Error> {
            self.1 -= 1;
            Ok(())
        }
    }
    let fake = RefCell::new(Fake {
        mail: vec![mail("a", 0)],
        ..Fake::default()
    });
    let budget = budget();
    let mut room = Room::new(&budget).unwrap();
    let mut source = Source::open(Breaks(&fake, 1), SESSION, &mut room).unwrap();
    source.remote.1 = 3;
    let (page, _) = source.page(Mark::default(), PAGE, &mut room).unwrap();
    source.remote.1 = 5;
    let bytes = source.body(&page[0], &budget).unwrap();
    assert_eq!(&bytes[..], &fake.borrow().mail[0].bytes[..]);
}

#[test]
fn an_address_takes_no_field_that_is_not_known() {
    let filled = |template| {
        let template = Template {
            template,
            fields: [("a", "1/2"), ("b", "\u{e9}"), ("c", "~"), ("d", "")],
        };
        let admission = td_alloc::Alloc::UNLIMITED;
        td_alloc::format_in(&admission, format_args!("{template}")).ok()
    };
    assert_eq!(
        filled("x/{a}/{b}{c}?{d}").as_deref(),
        Some("x/1%2F2/%C3%A9~?")
    );
    assert_eq!(filled("x/{e}"), None);
    assert_eq!(filled("x/{a"), None);
}

#[test]
fn a_failure_there_is_told_from_one_that_waiting_ends() {
    use outbound_http::Error as E;
    for (said, error) in [
        (E::Status(401), Error::SignIn),
        (E::Status(404), Error::Gone),
        (E::Status(429), Error::Away),
        (E::Status(503), Error::Away),
        (E::Status(500), Error::Fails),
        (E::Transport, Error::Away),
        (E::Deadline, Error::Away),
        (E::Status(302), Error::Answer("status")),
        (E::Invalid, Error::Answer("address")),
    ] {
        assert_eq!(refused(said), error);
    }
}
