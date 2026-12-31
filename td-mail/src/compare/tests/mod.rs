use super::*;
use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;
use td_json::json;

/// (id, received, bytes, folders, flags)
type Mail = (&'static str, u32, &'static str, &'static str, &'static str);

/// A server that has what a test says, and answers as the test says first.
struct Fake {
    folders: Vec<Mailbox>,
    mail: Mutex<Vec<Mail>>,
    /// What the next questions for a message's bytes come to.
    bodies: Mutex<Vec<Trouble>>,
    /// The same for a page.
    pages: Mutex<Vec<Trouble>>,
    read: Mutex<Vec<String>>,
    limits: Mutex<Vec<usize>>,
    /// The most that a page may ask for.
    most: usize,
    /// What happens to the mail behind so many more pages.
    then: Mutex<Option<(usize, Change)>>,
    /// Whether it gives nothing from each second place on.
    odd: bool,
    /// The ids and the number of all that it gives instead, by how often it
    /// was asked and for which place.
    made: Option<fn(usize, u64) -> ([String; 2], u64)>,
    /// The message that it names in the list and does not give.
    hides: &'static str,
    /// How often it was asked for its folders, if it is away each second time.
    flaps: Option<Mutex<u32>>,
    /// How many messages it says to have beside those that it lists.
    more: u64,
    /// What each time has behind its seconds.
    fraction: Option<&'static str>,
    /// The most that it gives of a page, by how often it was asked.
    gives: fn(usize) -> usize,
}

type Change = Box<dyn FnOnce(&mut Vec<Mail>) + Send>;

/// `id name role parent`, with `-` for none.
fn folders(all: &[&str]) -> Vec<Mailbox> {
    let folder = |text: &&str| {
        let mut words = text.split(' ').map(|word| word.replace('_', " "));
        let mut word = || words.next().filter(|word| word != "-");
        Mailbox {
            id: word().unwrap(),
            name: word().unwrap(),
            role: word(),
            parent_id: word(),
            total_emails: 0,
            unread_emails: 0,
            sort_order: 0,
        }
    };
    all.iter().map(folder).collect()
}

fn fake(all: &[&str], mail: &[Mail]) -> Fake {
    Fake {
        folders: folders(all),
        mail: Mutex::new(mail.to_vec()),
        bodies: Mutex::default(),
        pages: Mutex::default(),
        read: Mutex::default(),
        limits: Mutex::default(),
        most: 2,
        then: Mutex::default(),
        odd: false,
        made: None,
        hides: "-",
        flaps: None,
        more: 0,
        fraction: None,
        gives: |_| usize::MAX,
    }
}

impl Server for Fake {
    fn folders(&self) -> Result<Vec<Mailbox>, Trouble> {
        if let Some(asked) = &self.flaps {
            let mut asked = asked.lock().unwrap();
            *asked += 1;
            if *asked % 2 == 0 {
                return Err(Trouble::Away("away".into()));
            }
        }
        Ok(self.folders.clone())
    }

    fn page(&self, position: u64, limit: usize) -> Result<(Json, Json), Trouble> {
        let asked = {
            let mut limits = self.limits.lock().unwrap();
            limits.push(limit);
            limits.len()
        };
        assert!(asked < 10_000, "it asks for ever");
        if let Some(made) = self.made {
            let (ids, total) = made(asked, position);
            let message = |id: &String| {
                json!({
                    "id": id, "blobId": id, "receivedAt": "2026-12-30T10:00:00Z",
                    "size": 1, "mailboxIds": {}, "keywords": {}
                })
            };
            let list: Vec<_> = ids.iter().map(message).collect();
            let ids: Vec<_> = ids.iter().map(|id| json!(id)).collect();
            return Ok((
                json!({ "ids": ids, "position": position, "total": total }),
                json!({ "list": list }),
            ));
        }
        if let Some(trouble) = self.pages.lock().unwrap().pop() {
            return Err(trouble);
        }
        let mut mail = self.mail.lock().unwrap();
        let mut then = self.then.lock().unwrap();
        if then.as_ref().is_some_and(|then| then.0 == 0) {
            (then.take().unwrap().1)(&mut mail);
        } else if let Some((pages, _)) = then.as_mut() {
            *pages -= 1;
        }
        let set = |names: &str| {
            let names = names
                .split_whitespace()
                .map(|name| (name.to_string(), json!(true)));
            Json::Obj(names.collect())
        };
        let limit = if self.odd && position % 2 == 1 {
            0
        } else {
            limit.min((self.gives)(asked))
        };
        let part: Vec<_> = mail.iter().skip(position as usize).take(limit).collect();
        let ids: Vec<_> = part.iter().map(|mail| json!(mail.0)).collect();
        let list: Vec<_> = part
            .iter()
            .filter(|mail| mail.0 != self.hides)
            .map(|(id, received, bytes, folders, flags)| {
                json!({
                    "id": id,
                    "blobId": format!("blob-{id}"),
                    // The new server's ids are numbers.
                    "receivedAt": format!(
                        "2026-12-30T10:00:{received:02}{}Z",
                        match self.fraction {
                            Some(fraction) => fraction,
                            None if id.bytes().all(|b| b.is_ascii_digit()) => ".000",
                            None => "",
                        }
                    ),
                    "size": bytes.len(),
                    "mailboxIds": set(folders),
                    "keywords": set(flags)
                })
            })
            .collect();
        let total = mail.len() as u64 + self.more;
        Ok((
            json!({ "ids": ids, "position": position, "total": total }),
            json!({ "list": list }),
        ))
    }

    fn page_limit(&self) -> usize {
        self.most
    }

    fn body(&self, blob: &str) -> Result<Vec<u8>, Trouble> {
        if let Some(trouble) = self.bodies.lock().unwrap().pop() {
            return Err(trouble);
        }
        self.read.lock().unwrap().push(blob.into());
        let mail = self.mail.lock().unwrap();
        let mail = mail
            .iter()
            .find(|mail| Some(mail.0) == blob.strip_prefix("blob-"));
        Ok(mail.unwrap().2.into())
    }
}

/// What a comparison comes to, and its text.
fn of(
    old: Fake,
    new: Fake,
    switched: bool,
    notes: Option<&std::path::Path>,
) -> (Option<bool>, String) {
    let note = |url| notes.map(|at| notes::Notes::open(at, url, "a").unwrap());
    let mut out = Vec::new();
    let waited = Mutex::new(Duration::ZERO);
    let wait = |pause| *waited.lock().unwrap() += pause;
    let sides = [("old", old, note("one")), ("new", new, note("two"))];
    let clean = compare(sides, switched, &wait, &mut out).unwrap();
    (clean, String::from_utf8(out).unwrap())
}

const OLD: &[&str] = &["i Inbox inbox", "w Work", "s Sub - w", "t Trash"];
const NEW: &[&str] = &[
    "1 INBOX inbox",
    "2 Trash trash",
    "3 Work",
    "4 Sub - 3",
    "5 Trash_(2)",
];

fn there() -> Vec<Mail> {
    vec![
        ("a", 1, "one", "i", "$seen"),
        ("b", 2, "two", "w s", "$Flagged $seen"),
        ("c", 3, "three", "t", ""),
        ("d", 3, "three", "i", ""),
        ("e", 4, "four", "s", ""),
    ]
}

fn here() -> Vec<Mail> {
    vec![
        ("9", 1, "one", "1", "$seen"),
        ("8", 2, "two", "4 3", "$seen $flagged"),
        ("7", 3, "three", "1", ""),
        ("6", 3, "three", "5", ""),
        ("5", 4, "four", "4", ""),
    ]
}

#[track_caller]
fn has(text: &str, line: &str) {
    assert!(
        text.lines().any(|one| one.contains(line)),
        "no {line:?} in\n{text}"
    );
}

#[test]
fn a_copied_account_has_nothing_unexplained() {
    let (clean, text) = of(fake(OLD, &there()), fake(NEW, &here()), false, None);
    assert_eq!(clean, Some(true), "{text}");
    has(&text, "same, Trash at old");
    has(&text, "Work/Sub");
    has(
        &text,
        "5 messages are the same in time, size, folders and flags",
    );
    assert!(text.ends_with("Nothing is unexplained: all 5 messages of old are at new.\n"));
    assert!(!text.contains("differs"), "{text}");
}

/// Each fault that a copy can have is counted, and changes the digest of the
/// folder that it is in.
#[test]
fn each_difference_is_named() {
    let changed = |change: &dyn Fn(&mut Vec<Mail>)| {
        let mut mail = here();
        change(&mut mail);
        let (clean, text) = of(fake(OLD, &there()), fake(NEW, &mail), false, None);
        assert_eq!(clean, Some(false), "{text}");
        has(&text, "differs");
        has(&text, "1 differences are unexplained");
        text
    };
    has(
        &changed(&|mail| mail.retain(|mail| mail.0 != "8")),
        "missing: 2026-12-30T10:00:02Z, 3 bytes, old there is b, in Work, Work/Sub; $flagged $seen",
    );
    has(
        &changed(&|mail| mail[0].4 = ""),
        "other folders or flags: 2026-12-30T10:00:01Z",
    );
    has(&changed(&|mail| mail[4].3 = "3"), "    new: 5, in Work");
    has(&changed(&|mail| mail[4].3 = ""), "    new: 5, in no folder");
    has(
        &changed(&|mail| mail.push(("0", 9, "more", "3", ""))),
        "only here: 2026-12-30T10:00:09Z",
    );
    // Of two alike the one in the right folder is the partner.
    has(
        &changed(&|mail| mail[3].3 = "3"),
        "    old: c, in Trash (2)",
    );

    let other = |at: usize, mail: Mail| {
        let mut all = here();
        all[at] = mail;
        of(fake(OLD, &there()), fake(NEW, &all), false, None).1
    };
    let text = other(0, ("9", 5, "one", "1", "$seen"));
    has(&text, "missing: 2026-12-30T10:00:01Z");
    has(&text, "only here: 2026-12-30T10:00:05Z");
    has(&text, "2 differences are unexplained");
    has(
        &other(0, ("9", 1, "ones", "1", "$seen")),
        "2 differences are unexplained",
    );
}

#[test]
fn what_was_deleted_there_and_what_came_since_is_explained() {
    let mut mail = here();
    mail[4].3 = "2";
    let mut less = there();
    less.pop();
    let deleted = || fake(OLD, &less);
    let (clean, text) = of(deleted(), fake(NEW, &mail), false, None);
    assert_eq!(clean, Some(true), "{text}");
    has(&text, "deleted: 2026-12-30T10:00:04Z");
    has(
        &text,
        "1 messages were deleted at old and lie in the Trash at new",
    );

    // Changed and new here: explained by the switch, and only by that.
    mail[0].4 = "$answered";
    mail.push(("0", 9, "more", "1", ""));
    let (clean, text) = of(deleted(), fake(NEW, &mail), false, None);
    assert_eq!(clean, Some(false));
    has(&text, "2 differences are unexplained");
    let (clean, text) = of(deleted(), fake(NEW, &mail), true, None);
    assert_eq!(clean, Some(true), "{text}");
    has(&text, "2 messages came or changed since the switch");

    // What is missing is never explained.
    mail.remove(1);
    assert_eq!(of(deleted(), fake(NEW, &mail), true, None).0, Some(false));
}

#[test]
fn a_folder_is_known_by_role_name_number_or_its_mail() {
    let old = &[
        "i Inbox inbox",
        "j Junk junk",
        "a A",
        "b B",
        "e Empty",
        "n Näme",
    ];
    let new = &["1 Inbox inbox", "2 Spam junk", "3 A", "4 B_(12)", "5 Other"];
    let mail = [("1", 1, "x", "n", ""), ("2", 2, "yy", "a", "")];
    let same = [("1", 1, "x", "5", ""), ("2", 2, "yy", "3", "")];
    let (clean, text) = of(fake(old, &mail), fake(new, &same), false, None);
    has(&text, "same, Junk at old");
    has(&text, "same, B at old");
    has(&text, "same, Näme at old");
    // One without mail and without its name is not found, and that is said.
    has(&text, "same, no such folder at new");
    assert_eq!(clean, Some(false));
    has(&text, "1 differences are unexplained");
    // Folders that lie in each other end.
    let round = &["a A - b", "b B - a"];
    assert!(of(fake(round, &[]), fake(round, &[]), false, None)
        .0
        .is_some());
}

/// Of several messages with one time and size each says where a folder is, and
/// no more of them than it has.
#[test]
fn a_folder_is_known_by_all_messages_that_are_alike() {
    let old = &["a A", "n Name"];
    let new = &["1 A", "2 Other"];
    let ids = ["1", "2", "3", "4", "5"];
    for other in 0..ids.len() {
        let mail = |[a, n]: [&'static str; 2]| {
            let mut at = 0..;
            ids.map(|id| {
                let inside = if at.next() == Some(other) { n } else { a };
                (id, 1, "x", inside, "")
            })
        };
        let old = fake(old, &mail(["a", "n"]));
        let new = fake(new, &mail(["1", "2"]));
        let (clean, text) = of(old, new, false, None);
        assert_eq!(clean, Some(true), "{other}: {text}");
        has(&text, "same, Name at old");
    }

    let new = &["1 Many", "2 Other"];
    let mail = [("1", 1, "x", "n", ""), ("2", 2, "yy", "n", "")];
    let same = [
        ("1", 1, "x", "2", ""),
        ("2", 2, "yy", "2", ""),
        ("3", 1, "x", "1", ""),
        ("4", 1, "x", "1", ""),
        ("5", 1, "x", "1", ""),
    ];
    let (_, text) = of(fake(old, &mail), fake(new, &same), false, None);
    has(&text, "same, Name at old");
    // The other folder there, and three messages.
    has(&text, "4 differences are unexplained");
}

/// Mail that goes moves the rest of the list, and what comes hides it from
/// the numbers.
#[test]
fn a_list_that_changes_while_it_is_read_hides_no_message() {
    let all = there();
    // `c` is not at the new server, and goes to where the first page was.
    let mut lacks = here();
    lacks.remove(3);
    let came = ("z", 9, "more", "i", "");
    for comes in [false, true] {
        let old = fake(OLD, &all);
        let change: Change = Box::new(move |mail| {
            mail.remove(0);
            mail.extend(comes.then_some(came));
        });
        *old.then.lock().unwrap() = Some((1, change));
        let (clean, text) = of(old, fake(NEW, &lacks), false, None);
        assert_eq!(clean, Some(false), "{text}");
        has(&text, "missing: 2026-12-30T10:00:03Z");
    }

    // Whatever goes, and whenever: what is there all the time is listed.
    for limit in [2, 3, 4] {
        for pages in 0..6 {
            for gone in 0..1 << all.len() {
                for first in [false, true] {
                    let old = Fake {
                        most: limit,
                        ..fake(OLD, &all)
                    };
                    let goes = move |at: usize| gone >> at & 1 == 1;
                    let change: Change = Box::new(move |mail| {
                        let mut at = 0..;
                        mail.retain(|_| !at.next().is_some_and(goes));
                        for at in (0..5).filter(|at| goes(*at)) {
                            mail.push((["v", "w", "x", "y", "z"][at], 9, "more", "i", ""));
                        }
                        if first {
                            mail.insert(0, ("0", 0, "early", "i", ""));
                        }
                    });
                    *old.then.lock().unwrap() = Some((pages, change));
                    let stop = AtomicBool::new(false);
                    let account = read::account("old", &old, None, &|_| {}, &stop).unwrap();
                    for (at, mail) in all.iter().enumerate().filter(|(at, _)| !goes(*at)) {
                        let mut listed = account.messages.iter();
                        assert!(
                            listed.any(|message| message.id == mail.0),
                            "{at} is not listed: {limit} {pages} {gone:b} {first}"
                        );
                    }
                }
            }
        }
    }

    // The number of all is no proof if one is not given and another went.
    let ids = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"];
    let mail = ids.map(|id| (id, 1, "one", "i", ""));
    let old = Fake {
        most: 8,
        hides: "j",
        ..fake(OLD, &mail)
    };
    let change: Change = Box::new(|mail| drop(mail.remove(0)));
    *old.then.lock().unwrap() = Some((1, change));
    let new = mail.map(|mail| (mail.0, 1, "one", "1", ""));
    let new = fake(NEW, new.get(..9).unwrap());
    let (clean, text) = of(old, new, false, None);
    assert_eq!(clean, Some(false), "{text}");
    has(&text, "old says that it has 9 messages and listed 8");

    // One that has nothing at each second place has no list to compare.
    let odd = Fake {
        odd: true,
        ..fake(OLD, &all)
    };
    assert_eq!(of(odd, fake(NEW, &here()), false, None).0, None);
}

/// The pages of a server that gives less than is asked for overlap by what it
/// gives.
#[test]
fn a_server_may_give_smaller_pages() {
    let ids = "a b c d e f g h i j k l m n o p q r s t".split(' ');
    let mail: Vec<Mail> = ids.map(|id| (id, 1, "one", "i", "")).collect();
    let gives: [(fn(usize) -> usize, usize); 6] = [
        (|_| 11, 2),
        (|_| 10, 3),
        (|_| 5, 5),
        (|_| 2, 19),
        // As many as lie over the page before, and less than that.
        (|asked| if asked == 1 { 15 } else { 3 }, 5),
        (|asked| if asked == 1 { 15 } else { 2 }, 7),
    ];
    for (at, (gives, pages)) in gives.into_iter().enumerate() {
        let server = Fake {
            most: 40,
            gives,
            ..fake(OLD, &mail)
        };
        let stop = AtomicBool::new(false);
        let account = read::account("old", &server, None, &|_| {}, &stop).unwrap();
        assert_eq!((account.messages.len(), account.said), (20, 20), "{at}");
        assert_eq!(server.limits.lock().unwrap().len(), pages, "{at}");
    }
}

/// Whatever a server answers, the questions end, and what is no list is not
/// taken for one.
#[test]
fn every_list_ends() {
    let made: &[fn(usize, u64) -> ([String; 2], u64)] = &[
        // Others each time, and more than were there.
        |asked, at| ([format!("{asked}-{at}"), format!("{asked}+{at}")], 10),
        // One more behind each that is listed.
        |_, at| ([at.to_string(), (at + 1).to_string()], at + 10),
        // The same everywhere, and very many of them.
        |_, _| (["a".into(), "b".into()], u64::MAX),
        // Two lists by turns.
        |asked, at| {
            let list = asked % 2;
            ([format!("{list}-{at}"), format!("{list}-{}", at + 1)], 10)
        },
    ];
    for (at, made) in made.iter().enumerate() {
        let server = Fake {
            made: Some(*made),
            ..fake(OLD, &[])
        };
        let stop = AtomicBool::new(false);
        let account = read::account("old", &server, None, &|_| {}, &stop);
        assert!(account.is_none(), "{at}");
    }
}

/// Two messages in folders that no list has are not in the same one.
#[test]
fn a_folder_that_is_not_listed_is_unexplained() {
    for (there_in, here_in, switched, more) in [
        ("x", "y", false, 2),
        ("x", "y", true, 2),
        ("x", "1", true, 1),
        ("i", "y", true, 1),
        ("i", "y", false, 2),
    ] {
        let (mut old, mut new) = (there(), here());
        (old[0].3, new[0].3) = (there_in, here_in);
        let (clean, text) = of(fake(OLD, &old), fake(NEW, &new), switched, None);
        assert_eq!(clean, Some(false), "{text}");
        has(&text, "folder not listed: 2026-12-30T10:00:01Z");
        has(&text, "in a folder that is not listed");
        has(&text, "4 messages are the same");
        has(&text, &format!("{more} differences are unexplained"));
    }
}

/// As many folders as td-mta has at most: neither the memory nor the time
/// goes with each here for each there.
#[test]
fn very_many_folders_find_each_other() {
    let of_all = |id: &str, name: &str| -> Vec<String> {
        let folder = |at: usize| match at {
            0..100 => format!("{id}{at} top{at}"),
            // Of the last hundred only the mail says which they are.
            9_900.. => format!("{id}{at} {name}{at}"),
            _ => format!("{id}{at} in{at} - {id}{}", at % 100),
        };
        (0..10_000).map(folder).collect()
    };
    let (old, new) = (of_all("a", "from"), of_all("b", "to"));
    let folders = |all: &[String]| {
        let all: Vec<&str> = all.iter().map(String::as_str).collect();
        folders(&all)
    };
    let mail = |inside| ("m", 1, "one", inside, "");
    let old = Fake {
        folders: folders(&old),
        ..fake(&[], &[mail("a9950 a500")])
    };
    let new = Fake {
        folders: folders(&new),
        ..fake(&[], &[mail("b9950 b500")])
    };
    let (clean, text) = of(old, new, false, None);
    assert_eq!(clean, Some(false));
    has(&text, "same, from9950 at old");
    has(&text, "top0/in500 ");
    has(&text, "1 messages are the same");
    has(&text, "99 differences are unexplained");
}

/// Not how it is written, and to the millisecond.
#[test]
fn a_time_is_compared_as_the_instant_that_it_is() {
    let compared = |a, b| {
        let (mut old, mut new) = (fake(OLD, &there()), fake(NEW, &here()));
        (old.fraction, new.fraction) = (Some(a), Some(b));
        of(old, new, false, None)
    };
    for (a, b) in [
        (".5", ".500"),
        (".500000", ".5"),
        (".12", ".120"),
        (".123456", ".123"),
        (".1204", ".12"),
        (".0004", ""),
        (".000000", ""),
    ] {
        let (clean, text) = compared(a, b);
        assert_eq!(clean, Some(true), "{a} {b}\n{text}");
    }
    for (a, b) in [(".5", ".501"), (".05", ".5"), (".001", ""), (".", "")] {
        let (clean, text) = compared(a, b);
        assert_eq!(clean, Some(false), "{a} {b}\n{text}");
    }
}

#[test]
fn a_flag_that_a_server_names_twice_is_one() {
    let mut mail = there();
    mail[1].4 = "$Flagged $seen $Seen";
    let (clean, text) = of(fake(OLD, &mail), fake(NEW, &here()), false, None);
    assert_eq!(clean, Some(true), "{text}");
}

#[test]
fn a_folder_with_nothing_in_its_brackets_is_another() {
    let (old, new) = (
        &["i Inbox inbox", "w Work"],
        &["1 Inbox inbox", "2 Work_()"],
    );
    let (clean, text) = of(fake(old, &[]), fake(new, &[]), false, None);
    assert_eq!(clean, Some(false));
    has(&text, "Work  ");
    has(&text, "no such folder at new");
}

/// Control characters of a stranger do not reach the terminal.
#[test]
fn names_are_plain() {
    let bad = &["1 I\u{1b}[2J\u{202e}x inbox"];
    let (_, text) = of(fake(bad, &[]), fake(bad, &[]), false, None);
    has(&text, "I?[2J?x");
    let Trouble::Refused(text) = JmapError::Api("no\u{1b}[2J\u{202e}".into()).into() else {
        panic!("another trouble");
    };
    assert_eq!(text, "API error: no?[2J?");
}

#[test]
fn every_byte_is_compared_and_an_interrupted_reading_goes_on() {
    let directory = crate::testing::tempdir().unwrap();
    let at = Some(directory.path());
    let (clean, text) = of(fake(OLD, &there()), fake(NEW, &here()), false, at);
    assert_eq!(clean, Some(true), "{text}");
    has(&text, "every byte");
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);

    let mut other = here();
    other[0].2 = "own";
    let (clean, text) = of(fake(OLD, &there()), fake(NEW, &other), false, at);
    assert_eq!(clean, Some(false));
    has(&text, "other bytes: 2026-12-30T10:00:01Z");
    has(&text, "1 differences are unexplained");

    // The sign-in ends behind the first two messages: `pop` takes the last.
    let cut = fake(OLD, &there());
    let read = RefCell::new(0);
    let ends = || {
        *read.borrow_mut() += 1;
        Trouble::Ends("signed out".into())
    };
    {
        // Two that are known already, and then the end.
        let mut notes = notes::Notes::open(directory.path(), "one", "a").unwrap();
        for (id, bytes) in [("a", "one"), ("b", "two")] {
            use td_primitives::sha::{Digest, Sha256};
            notes.add(id, &Sha256::digest(bytes.as_bytes())).unwrap();
        }
        cut.bodies.lock().unwrap().push(ends());
    }
    assert_eq!(of(cut, fake(NEW, &here()), false, at).0, None);
    // A line that was cut off does no harm.
    for file in std::fs::read_dir(directory.path()).unwrap() {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(file.unwrap().path())
            .unwrap();
        // They say what mail there is, which is nobody else's business.
        let mode = file.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::io::Write::write_all(&mut file, b"c 12").unwrap();
    }
    let again = fake(OLD, &there());
    let stop = AtomicBool::new(false);
    let notes = notes::Notes::open(directory.path(), "one", "a").unwrap();
    let account = read::account("old", &again, Some(notes), &|_| {}, &stop).unwrap();
    assert_eq!(account.unread(), 0);
    assert_eq!(*again.read.lock().unwrap(), ["blob-c", "blob-d", "blob-e"]);
}

#[test]
fn a_server_that_is_away_is_waited_for_and_one_message_is_not() {
    let away = || Trouble::Away("away".into());
    let refused = || Trouble::Refused("too much".into());
    let account = |fake: &Fake, notes| {
        let waited = Mutex::new(Duration::ZERO);
        let wait = |pause| *waited.lock().unwrap() += pause;
        let stop = AtomicBool::new(false);
        let account = read::account("old", fake, notes, &wait, &stop);
        let read = account.map(|account| (account.messages.len(), account.unread()));
        (read, waited.into_inner().unwrap().as_secs())
    };
    let server = fake(OLD, &there());
    server
        .pages
        .lock()
        .unwrap()
        .extend([away(), away(), away()]);
    assert_eq!(account(&server, None), (Some((5, 0)), 7));
    // Not for ever.
    server.pages.lock().unwrap().extend((0..20).map(|_| away()));
    assert_eq!(account(&server, None), (None, 511));
    // A page that is too much for it is made smaller.
    let server = fake(OLD, &there());
    let server = Fake { most: 5, ..server };
    server.pages.lock().unwrap().push(refused());
    assert_eq!(account(&server, None), (Some((5, 0)), 0));
    assert_eq!(
        server.limits.lock().unwrap().get(..4),
        Some(&[5, 2, 2, 2][..])
    );

    let directory = crate::testing::tempdir().unwrap();
    let notes = || Some(notes::Notes::open(directory.path(), "one", "a").unwrap());
    server
        .bodies
        .lock()
        .unwrap()
        .extend([away(), away(), away()]);
    assert_eq!(account(&server, notes()), (Some((5, 1)), 2));
    server
        .bodies
        .lock()
        .unwrap()
        .push(Trouble::Refused("404".into()));
    assert_eq!(account(&server, notes()), (Some((5, 1)), 0));
    assert_eq!(account(&server, notes()), (Some((5, 0)), 0));

    // One that goes whenever it is asked for this message, and comes back:
    // the message is given up, and the others are read.
    let server = Fake {
        flaps: Some(Mutex::default()),
        ..fake(OLD, &there())
    };
    let directory = crate::testing::tempdir().unwrap();
    let notes = Some(notes::Notes::open(directory.path(), "one", "a").unwrap());
    server
        .bodies
        .lock()
        .unwrap()
        .extend((0..12).map(|_| away()));
    assert_eq!(account(&server, notes), (Some((5, 1)), 8));
}

#[test]
fn a_message_that_does_not_come_or_is_not_listed_is_unexplained() {
    let directory = crate::testing::tempdir().unwrap();
    let old = fake(OLD, &there());
    old.bodies
        .lock()
        .unwrap()
        .push(Trouble::Refused("404".into()));
    let (clean, text) = of(old, fake(NEW, &here()), false, Some(directory.path()));
    assert_eq!(clean, Some(false));
    has(&text, "old did not give 1 messages to read");
    // The report stands alone: it names the message and the reason.
    has(&text, "    404");
    has(
        &text,
        "not read: 2026-12-30T10:00:01Z, 3 bytes, old there is a, in INBOX; $seen",
    );
    has(&text, "1 differences are unexplained");
    has(&text, "4 messages are the same");
    has(&text, "not all read");

    // Two that nobody read are not the same in every byte, whoever has used
    // the new one since.
    let one = |all, mail: Mail| {
        let server = fake(all, &[mail]);
        let trouble = Trouble::Refused("too long".into());
        server.bodies.lock().unwrap().push(trouble);
        server
    };
    for (flags, switched, more) in [("$seen", false, 2), ("", false, 3), ("", true, 3)] {
        let old = one(OLD, ("a", 1, "one", "i", "$seen"));
        let new = one(NEW, ("9", 1, "one", "1", flags));
        let directory = crate::testing::tempdir().unwrap();
        let (clean, text) = of(old, new, switched, Some(directory.path()));
        assert_eq!(clean, Some(false));
        has(&text, "0 messages are the same");
        has(&text, &format!("{more} differences are unexplained"));
        assert_eq!(text.contains("flags, and not read: "), flags.is_empty());
    }

    let mut old = fake(OLD, &there());
    old.more = 2;
    let (clean, text) = of(old, fake(NEW, &here()), false, None);
    assert_eq!(clean, Some(false));
    has(&text, "old says that it has 7 messages and listed 5");
    has(&text, "2 differences are unexplained");

    // However many a server says that it has, they do not come to none.
    let ends = "18446744073709551615 differences are unexplained: each has a line above.\n";
    let (mut old, mut new) = (fake(OLD, &there()), fake(NEW, &here()));
    (old.more, new.more) = (1 << 63, 1 << 63);
    let (clean, text) = of(old, new, false, None);
    assert!(clean == Some(false) && text.ends_with(ends), "{text}");
    let mut old = fake(&["i Inbox inbox", "w Work"], &[]);
    old.more = u64::MAX;
    let (clean, text) = of(old, fake(&["1 Inbox inbox"], &[]), false, None);
    assert!(clean == Some(false) && text.ends_with(ends), "{text}");
}

/// An id that would not be one word of one line is read again each time.
#[test]
fn an_odd_id_is_not_noted() {
    let directory = crate::testing::tempdir().unwrap();
    let open = || notes::Notes::open(directory.path(), "one", "a").unwrap();
    let mut notes = open();
    let line = format!("x\nb {}", "11".repeat(32));
    // With another line end behind it the digest is a whole line, and so
    // would be the one of the message `b`.
    let whole = format!("{line}\ni");
    for id in [
        line.as_str(),
        &whole,
        "c d",
        "e\t",
        "f\r",
        "",
        "g\u{85}",
        "h",
    ] {
        notes.add(id, &[7; 32]).unwrap();
    }
    drop(notes);
    let notes = open();
    for id in ["x", "b", "i", "c", "e", "e\t", "f", "f\r", "", "g\u{85}"] {
        assert_eq!(notes.get(id), None, "{id:?}");
    }
    assert_eq!(notes.get("h"), Some([7; 32]));
}

#[test]
fn the_notes_are_the_users_own() {
    let directory = crate::testing::tempdir().unwrap();
    let at = directory.path().join("state/compare");
    notes::Notes::open(&at, "one", "a").unwrap();
    for at in [at.as_path(), at.parent().unwrap()] {
        let mode = std::fs::metadata(at).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}

#[test]
fn the_arguments_are_two_accounts() {
    let args = |text: &str| text.split(' ').map(String::from).collect::<Vec<_>>();
    assert_eq!(Request::parse(&args("--cli")), None);
    let all = args("--compare a b --read-all --config=/x");
    let request = Request {
        old: "a",
        new: "b",
        read_all: true,
        switched: false,
    };
    assert_eq!(Request::parse(&all), Some(Ok(request)));
    for bad in [
        "--compare a",
        "--compare a a",
        "--compare a b c",
        "--compare a b --all",
    ] {
        assert_eq!(Request::parse(&args(bad)), Some(Err(USAGE)), "{bad}");
    }
}
