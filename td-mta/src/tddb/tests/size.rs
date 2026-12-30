//! How long an account of a hundred thousand messages takes. It is measured
//! by hand, with an optimized build:
//! `TD_MTA_TEST_MESSAGES=100000 .. a_large_account --ignored --nocapture`.
use super::{
    super::{Owner, Pass},
    blobs::with_a_photo,
    changes::{ask, inbox, set, TO},
    sending::{drafted, hand_in},
    *,
};
use crate::{
    copying::{self, Ask, Mark, Remote, Room, Source, PAGE},
    outbound_http,
};
use std::{ffi::OsStr, path::Path};

/// The folders beside the Inbox, and the messages moved to each but the first, which gets a tenth
/// of all.
const FOLDERS: usize = 1000;
const EACH: usize = 10;

fn time<V>(what: &str, run: impl FnOnce() -> V) -> V {
    let began = Instant::now();
    let value = run();
    println!("{:>9.3} s  {what}", began.elapsed().as_secs_f64());
    value
}

/// What the store server has spent so far.
fn spent(site: &Site) -> [f64; 2] {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", site.store.process())).unwrap();
    // The 14th and 15th fields, after the program's name in brackets.
    let after = stat.rsplit(')').next().unwrap();
    let ticks: f64 = after
        .split_ascii_whitespace()
        .skip(11)
        .take(2)
        .map(|field| field.parse::<f64>().unwrap())
        .sum();
    [ticks / 100.0, site.store.stat("checkpoints ") as f64]
}

fn mail(number: usize) -> String {
    let rare = if number.is_multiple_of(10_000) {
        "zebra "
    } else {
        ""
    };
    let greeting = if number.is_multiple_of(100) {
        "Привет, как дела? "
    } else {
        ""
    };
    format!(
        "From: Sender {} <s{}@sender.test>\r\nTo: alice@example.test\r\n\
         Subject: Message {number}\r\nMessage-ID: <{number}@sender.test>\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\r\n\
         hello Alice, {rare}{greeting}this is number {number} of many, and ok.\r\n",
        number % 500,
        number % 500
    )
}

#[test]
#[ignore = "a measurement of many minutes"]
fn a_large_account() {
    let messages: usize =
        std::env::var("TD_MTA_TEST_MESSAGES").map_or(2000, |number| number.parse().unwrap());
    let frames = std::env::var("TD_MTA_TEST_FRAMES").unwrap_or("8192".to_owned());
    let server = Server::sized(
        td_mta_schema::SCHEMA,
        "256M",
        &format!("connections 64\ncache-frames {frames}\nmax-size 256G\n"),
    );
    let mut site = Site::on(td_mta_schema::SCHEMA, server);
    site.quotas.blob_count = 1_000_000;
    site.quotas.body_bytes = 1 << 34;
    site.quotas.queue_submissions = 10_000;
    let changes = |state: &Json| {
        let args = json!({"sinceState": state.clone(), "maxChanges": 256});
        ask(site.service(), &site.phone, "Email/changes", args)
    };
    let state = || {
        let args = json!({"ids": []});
        ask(site.service(), &site.phone, "Email/get", args)["state"].clone()
    };

    let empty = state();
    time(&format!("{messages} messages arrive"), || {
        let (mut began, mut before) = (Instant::now(), spent(&site));
        for number in 0..messages {
            deliver(site.service(), TO, &mail(number));
            if number % 5_000 == 4_999 {
                let now = spent(&site);
                let [cpu, checkpoints] = std::array::from_fn(|index| now[index] - before[index]);
                println!(
                    "{:>9.3} s  up to {}: the store worked {cpu:.1} s, \
                     {checkpoints} checkpoints",
                    began.elapsed().as_secs_f64(),
                    number + 1
                );
                (began, before) = (Instant::now(), now);
            }
        }
    });
    let recent = state();
    let folders: Vec<String> = time(&format!("{FOLDERS} folders"), || {
        (0..FOLDERS)
            .collect::<Vec<_>>()
            .chunks(50)
            .flat_map(|numbers| {
                let new = |number: &usize| {
                    let name = json!({"name": format!("Folder {number:04}")});
                    (format!("f{number}"), name)
                };
                let create = Json::from(numbers.iter().map(new).collect::<Vec<_>>());
                let args = json!({"create": create});
                let made = ask(site.service(), &site.password, "Mailbox/set", args);
                numbers
                    .iter()
                    .map(|number| {
                        let id = &made["created"][format!("f{number}").as_str()]["id"];
                        id.as_str().unwrap_or_else(|| panic!("{made}")).to_owned()
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    });
    let page = |position: usize, limit: usize, filter: Json| {
        let args = json!({"filter": filter, "position": position, "limit": limit,
            "sort": [{"property": "receivedAt", "isAscending": false}]});
        ask(site.service(), &site.phone, "Email/query", args)
    };
    let ids = |answer: &Json| -> Vec<String> {
        let ids = answer["ids"].as_array();
        ids.unwrap_or_else(|| panic!("{answer}"))
            .iter()
            .map(|id| id.as_str().unwrap().to_owned())
            .collect()
    };
    let moves = messages / 10 + (FOLDERS - 1) * EACH;
    let filed: Vec<String> = (0..moves)
        .step_by(256)
        .flat_map(|position| ids(&page(position, 256, json!(null))))
        .collect();
    time(&format!("{moves} messages moved, 256 at once"), || {
        let to = |index: usize| match index.checked_sub(messages / 10) {
            None => &folders[0],
            Some(rest) => &folders[1 + rest / EACH],
        };
        let moved: Vec<_> = filed.iter().take(moves).enumerate().collect();
        for some in moved.chunks(256) {
            let update = |(index, id): &(usize, &String)| {
                let folder = to(*index).as_str();
                ((*id).clone(), json!({"mailboxIds": {folder: true}}))
            };
            let update = Json::from(some.iter().map(update).collect::<Vec<_>>());
            let done = set(&site, &site.password, json!({"update": update}));
            assert_eq!(done["notUpdated"], json!(null));
        }
    });

    let search = |text: &str, total: bool| {
        let args = json!({"filter": {"text": text}, "limit": 50, "calculateTotal": total});
        let answer = time(&format!("  search {text:?}, total {total}"), || {
            ask(site.service(), &site.phone, "Email/query", args)
        });
        let ids = answer["ids"].as_array().map(|ids| ids.len());
        println!(
            "             {ids:?} of {} {}",
            answer["total"], answer["description"]
        );
    };
    println!("before the index has any:");
    for text in ["hello", "zebra"] {
        search(text, false);
    }
    time("the index is filled", || {
        let mut entropy = SystemEntropy::try_new().unwrap();
        let mut pass = Pass::default();
        let job = Instant::now() + Duration::from_secs(24 * 3600);
        while site
            .service()
            .index_next(&mut pass, job, &mut entropy)
            .unwrap()
        {}
        assert_eq!(pass.added, messages as u64);
    });
    for text in ["hello", "zebra", "Привет", "ok", "qx", "hello zebra"] {
        for total in [false, true] {
            search(text, total);
        }
    }

    time("the folders", || {
        let list = ask(
            site.service(),
            &site.phone,
            "Mailbox/get",
            json!({"ids": null}),
        );
        assert_eq!(list["list"].as_array().unwrap().len(), FOLDERS + 1);
    });
    let within = json!({"inMailbox": inbox()});
    let first = time("the Inbox's first 256", || {
        ids(&page(0, 256, within.clone()))
    });
    time("the Inbox from its middle", || {
        ids(&page(messages / 2, 256, within.clone()))
    });
    time("a folder of ten", || {
        ids(&page(0, 256, json!({"inMailbox": folders[100]})))
    });
    time("what a list shows of 256", || {
        let args = json!({"ids": first, "properties":
            ["from", "to", "subject", "receivedAt", "keywords", "mailboxIds"]});
        let shown = ask(site.service(), &site.phone, "Email/get", args);
        assert_eq!(shown["list"].as_array().unwrap().len(), first.len());
    });
    let far = time("changes since the first message", || changes(&empty));
    println!("             {}", far["type"]);
    let mut since = recent;
    let mut pages = 0;
    time("changes since the last arrived", || loop {
        let page = changes(&since);
        assert_eq!(page["type"], json!(null), "{page}");
        since = page["newState"].clone();
        pages += 1;
        if page["hasMoreChanges"] == json!(false) {
            break;
        }
    });
    println!("             {pages} pages");
    for (index, what) in [(100, "ten"), (0, "a tenth of all")] {
        let folder = folders[index].as_str();
        time(&format!("delete the emails of a folder of {what}"), || {
            loop {
                let some = ids(&page(0, 256, json!({"inMailbox": folder})));
                if some.is_empty() {
                    break;
                }
                let gone = set(&site, &site.password, json!({"destroy": some}));
                assert_eq!(gone["notDestroyed"], json!(null), "{gone}");
            }
        });
        let gone = time("and the folder", || {
            let args = json!({"destroy": [folder]});
            ask(site.service(), &site.password, "Mailbox/set", args)
        });
        assert_eq!(gone["destroyed"], json!([folder]), "{gone}");
    }

    let photo = with_a_photo(25_000_000);
    time("a message with 25 MB attached arrives", || {
        deliver(site.service(), TO, &photo);
    });
    time("and is shown", || {
        let newest = ids(&page(0, 1, json!({"inMailbox": inbox()})));
        let args = json!({"ids": newest, "properties": ["preview", "attachments"]});
        let shown = ask(site.service(), &site.phone, "Email/get", args);
        let part = &shown["list"][0]["attachments"][0];
        assert_eq!(part["name"], json!("photo.jpg"));
        assert_eq!(part["size"], json!((25_000_000 / 57 + 1) * 57));
    });

    let waiting = messages.min(2000);
    time(&format!("{waiting} messages handed in"), || {
        for _ in 0..waiting {
            let email = drafted(&site, json!({}));
            let sent = hand_in(site.service(), &site.password, &email, json!({}));
            assert!(sent["created"]["s"]["id"].as_str().is_some(), "{sent}");
        }
    });
    let command = |what: &str, args: &[&dyn AsRef<OsStr>]| {
        let args: Vec<&OsStr> = args.iter().map(|arg| arg.as_ref()).collect();
        time(what, || site.store.command(&args));
    };
    let (copy, run) = (site.store.file("copy"), site.store.run());
    command("backup", &[&"backup", &"--run", &run, &"--out", &copy]);
    command("verify the backup", &[&"verify-backup", &"--in", &copy]);
    let bytes = |file: &Path| std::fs::metadata(file).unwrap().len() >> 20;
    let store = site.store.file("mail.store");
    println!(
        "             {} MiB of a store of {}",
        bytes(&copy),
        bytes(&store)
    );
    let restored = site.store.file("restored");
    command(
        "restore",
        &[&"restore", &"--in", &copy, &"--store", &restored],
    );
    site.store.stop();
    std::fs::rename(&restored, &store).unwrap();
    time("the restored store starts", || site.store.start());
    site.store
        .command(&["barrier", "--run", run.to_str().unwrap(), "--clear"].map(OsStr::new));
    let end = Instant::now() + Duration::from_secs(3600);
    let mut owner = Owner::open(site.service().store, end, true).unwrap();
    let released = time("give up on what waited", || owner.release().unwrap());
    println!("             {released:?}");
}

/// This server, as the one that an account is copied from.
struct There<'s>(&'s Site);

impl Remote for There<'_> {
    fn ask(
        &mut self,
        ask: Ask<'_>,
        take: &mut dyn FnMut(&[u8]) -> Result<(), outbound_http::Error>,
    ) -> Result<(), copying::Error> {
        let account = json!({"urn:ietf:params:jmap:mail": local(ALICE)});
        let session = json!({"primaryAccounts": account, "apiUrl": "https://old.test/jmap",
            "downloadUrl": "https://old.test/{accountId}/{blobId}/{name}?type={type}"});
        let answer = match ask.body {
            None => session,
            Some(body) => {
                let body = td_json::parse_slice(body).unwrap();
                post(self.0.service(), self.0.phone.expose(), body).unwrap()
            }
        };
        take(answer.to_string().as_bytes()).map_err(copying::refused)
    }
}

/// How long the list takes from which an account is copied, when it is this
/// server's own: each page begins further behind, and the store counts what
/// is before it.
#[test]
#[ignore = "a measurement of many minutes"]
fn a_large_account_is_listed_to_be_copied() {
    let messages: usize =
        std::env::var("TD_MTA_TEST_MESSAGES").map_or(2000, |number| number.parse().unwrap());
    let server = Server::sized(
        td_mta_schema::SCHEMA,
        "256M",
        "connections 64\ncache-frames 8192\nmax-size 256G\n",
    );
    let mut site = Site::on(td_mta_schema::SCHEMA, server);
    site.quotas.blob_count = 1_000_000;
    site.quotas.body_bytes = 1 << 34;
    time(&format!("{messages} messages arrive"), || {
        for number in 0..messages {
            deliver(site.service(), TO, &mail(number));
        }
    });
    let mut room = Room::new(&site.budget).unwrap();
    let mut source = Source::open(There(&site), "https://old.test/", &mut room).unwrap();
    let (mut mark, mut found, mut pages, mut slowest) = (Mark::default(), 0, 0, 0.0);
    time("all pages", || loop {
        let began = Instant::now();
        let (page, next) = source.page(mark, PAGE, &mut room).unwrap();
        slowest = began.elapsed().as_secs_f64().max(slowest);
        pages += 1;
        found += page.len();
        match next {
            Some(next) => mark = next,
            None => break,
        }
    });
    println!("{pages} pages, of which the slowest took {slowest:.3} s");
    assert_eq!(found, messages);
    let total = time("the number of all", || source.total(&mut room));
    assert_eq!(total, Ok(Some(messages as u64)));

    let relay = Relay::with(&site.run, Role::Frontend, |_| None);
    let run = relay.run();
    let mut service = site.service();
    service.store.run = &run;
    let last = json!({"position": messages.saturating_sub(PAGE), "limit": PAGE,
        "sort": [{"property": "receivedAt", "isAscending": true}]});
    let last = ask(service, &site.phone, "Email/query", last);
    assert_eq!(last["ids"].as_array().unwrap().len(), messages.min(PAGE));
    let asked = relay.pages.load(std::sync::atomic::Ordering::SeqCst);
    println!("the list of the last page takes {asked} pages of the store");
}
