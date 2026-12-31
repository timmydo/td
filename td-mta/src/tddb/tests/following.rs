//! A copy that is made again takes over what changed on the other server
//! since, but for what was changed here.
use super::{
    super::{Count, Halt, Owner},
    changes::{ask, emails, folder, set},
    copying::{
        account, copy, copy_as, copy_by, copy_calmly, copy_so, copy_through, edit, folders, open,
        open_agreed, report, seen, state, store_run, Edit,
    },
    meanwhile::folder_id,
    settings::soon,
    *,
};
use crate::copying::tests::{folder as there, mail, Fake, Mail, SESSION};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Mutex,
    },
};

/// The names of a message's folders and its flags, both in order.
pub(super) type Places = (Vec<String>, Vec<String>);

fn subject(bytes: &str) -> String {
    let line = bytes
        .lines()
        .find_map(|line| line.strip_prefix("Subject: "));
    line.unwrap().to_owned()
}

/// Each message here by its subject. The numbers that the store keeps of
/// each folder are what they say.
pub(super) fn here(site: &Site) -> BTreeMap<String, Places> {
    let mut all = BTreeMap::new();
    let mut numbers = BTreeMap::<String, (u64, u64)>::new();
    for (bytes, mut folders, mut flags, ..) in seen(site) {
        folders.sort_unstable();
        flags.sort_unstable();
        let is_read = flags.iter().any(|one| one == "$seen" || one == "$draft");
        for folder in &folders {
            let (total, unread) = numbers.entry(folder.clone()).or_default();
            *total += 1;
            *unread += u64::from(!is_read);
        }
        assert!(all.insert(subject(&bytes), (folders, flags)).is_none());
    }
    let every = json!({"ids": null});
    let every = ask(site.service(), &site.password, "Mailbox/get", every);
    for one in every["list"].as_array().unwrap() {
        let number = |field: &str| one[field].as_u64().unwrap();
        let name = one["name"].as_str().unwrap();
        let own = numbers.get(name).copied().unwrap_or_default();
        let said = (number("totalEmails"), number("unreadEmails"));
        assert_eq!(said, own, "{name}");
    }
    all
}

/// The same of the other server.
pub(super) fn those(fake: &Fake) -> BTreeMap<String, Places> {
    let name = |id: &String| {
        let mut all = fake.folders.iter();
        let one = all.find(|one| one["id"] == json!(id.as_str())).unwrap();
        one["name"].as_str().unwrap().to_owned()
    };
    let one = |one: &Mail| {
        let mut folders: Vec<_> = one.folders.iter().map(name).collect();
        let mut flags = one.keywords.clone();
        folders.sort_unstable();
        flags.sort_unstable();
        (one.id.clone(), (folders, flags))
    };
    fake.mail.iter().map(one).collect()
}

/// The id here of the message with this subject.
pub(super) fn id_of(site: &Site, subject: &str) -> String {
    let ids = emails(site);
    let args = json!({"ids": ids, "properties": ["subject"]});
    let all = ask(site.service(), &site.password, "Email/get", args);
    let mut all = all["list"].as_array().unwrap().iter();
    let one = all.find(|one| one["subject"] == json!(subject)).unwrap();
    one["id"].as_str().unwrap().to_owned()
}

/// The owner changes this of a message here.
fn change(site: &Site, subject: &str, patch: Json) {
    let id = id_of(site, subject);
    let done = set(
        site,
        &site.password,
        json!({"update": {id.as_str(): patch}}),
    );
    assert!(done["notUpdated"].is_null(), "{subject}: {done:?}");
}

/// Messages get other folders and flags on both sides between the runs,
/// while others write to the account and connections to the store break.
#[test]
fn a_message_follows_what_changes_there_unless_it_was_changed_here() {
    let mut seed = 0x666f_6c6c_u64;
    let mut draw = |most: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        usize::try_from(seed % most as u64).unwrap()
    };
    let folders = ["in", "a", "b", "c"];
    let flags = ["$seen", "$draft", "$flagged", "x", "y"];
    for case in 0..12 {
        let site = Site::new();
        let mut fake = Fake::default();
        for id in &folders[1..] {
            fake.folders.push(there(id, &id.to_uppercase(), None, None));
        }
        for n in 0..6 {
            fake.mail.push(mail(&format!("m{n}"), 1_000 + n));
        }
        let fake = RefCell::new(fake);
        open(&site);
        copy(&site, &fake).unwrap();
        assert_eq!(here(&site), those(&fake.borrow()));
        let relay = Relay::with(&site.run, Role::Copy, move |before| {
            match (before * 7919 + case) % 9 {
                1 | 5 => Some(Cut::Before),
                3 => Some(Cut::After),
                _ => None,
            }
        });
        let mine = folder(&site, "Mine");
        let mut edited = BTreeSet::new();
        for round in 0..4 {
            for _ in 0..draw(3) {
                let id = format!("m{}", draw(6));
                change(&site, &id, json!({"mailboxIds": {mine.as_str(): true}}));
                edited.insert(id);
            }
            for _ in 0..draw(8) {
                let mut fake = fake.borrow_mut();
                let one = &mut fake.mail[draw(6)];
                let (folder, flag) = (folders[draw(4)], flags[draw(5)]);
                match draw(2) {
                    0 => toggle(&mut one.folders, folder),
                    _ => toggle(&mut one.keywords, flag),
                }
                if one.folders.is_empty() {
                    one.folders.push("in".into());
                }
            }
            let before = here(&site);
            let mut expected = those(&fake.borrow());
            for id in &edited {
                expected.insert(id.clone(), before[id].clone());
            }
            open(&site);
            let count = copy_calmly(&site, &relay.run(), &fake, 0).unwrap();
            assert_eq!((count.here, count.failed), (6, 0), "{case} {round}");
            assert_eq!(here(&site), expected, "{case} {round}");
        }
    }
}

fn toggle(list: &mut Vec<String>, name: &str) {
    let count = list.len();
    list.retain(|one| one != name);
    if list.len() == count {
        list.push(name.into());
    }
}

/// The same behind the switch, although nothing that changed there since
/// comes any more.
#[test]
fn a_new_long_message_that_is_cut_off_behind_the_switch_goes_on() {
    let sent = Arc::new(AtomicUsize::new(0));
    // The first of these is not cut off, and says how many there are.
    let (mut at, mut most, mut parts) = (usize::MAX, 0, 0);
    loop {
        for cut in [Cut::Before, Cut::After] {
            let site = Site::new();
            let fake = RefCell::new(account());
            open(&site);
            copy(&site, &fake).unwrap();
            fake.borrow_mut().mail.push(Mail {
                keywords: (0..650).map(|n| format!("w{n:03}")).collect(),
                ..mail("long", 2_000)
            });
            let counted = sent.clone();
            sent.store(0, Ordering::SeqCst);
            let relay = Relay::with(&site.run, Role::Copy, move |_| {
                (counted.fetch_add(1, Ordering::SeqCst) == at).then_some(cut)
            });
            open(&site);
            let wait = |_: Duration| false;
            let _ = copy_as(&site, &relay.run(), &fake, true, &wait);
            if at == usize::MAX {
                most = sent.load(Ordering::SeqCst);
            }
            let flags = here(&site).get("long").map_or(0, |one| one.1.len());
            parts += usize::from(0 < flags && flags < 650);
            fake.borrow_mut().mail[0].keywords = vec!["late".into()];
            for _ in 0..2 {
                let count = copy_new(&site, &site.run, &fake).unwrap();
                assert_eq!((count.here, count.less), (5, 0), "{at}");
                let now = here(&site);
                assert_eq!(now["long"].1.len(), 650, "{at}");
                assert_ne!(now["m1"].1, ["late"], "{at}");
                assert_eq!(state(&site).0, "complete", "{at}");
            }
        }
        at = at.wrapping_add(1);
        if at == most {
            break;
        }
    }
    assert!(parts > 2, "{parts}");
}

/// One that was changed here before it got the rest stays so, and each report
/// says that it lacks some of what it had there.
#[test]
fn a_message_that_was_cut_off_and_changed_here_since_stays_so() {
    for at in 0..40 {
        let site = Site::new();
        let fake = RefCell::new(account());
        open(&site);
        copy(&site, &fake).unwrap();
        fake.borrow_mut().mail.push(Mail {
            keywords: (0..650).map(|n| format!("w{n:03}")).collect(),
            ..mail("long", 2_000)
        });
        let sent = AtomicUsize::new(0);
        let relay = Relay::with(&site.run, Role::Copy, move |_| {
            (sent.fetch_add(1, Ordering::SeqCst) == at).then_some(Cut::Before)
        });
        open(&site);
        let wait = |_: Duration| false;
        let _ = copy_as(&site, &relay.run(), &fake, true, &wait);
        let flags = here(&site).get("long").map_or(0, |one| one.1.len());
        if flags == 0 || flags == 650 {
            continue;
        }
        change(&site, "long", json!({"keywords/$flagged": true}));
        let before = here(&site);
        for _ in 0..2 {
            let count = copy_new(&site, &site.run, &fake).unwrap();
            assert_eq!((count.here, count.less), (5, 1));
            assert_eq!(state(&site).0, "complete, see the report");
            assert!(report(&site).contains("was changed here since it was copied"));
            assert_eq!(here(&site), before);
        }
        return;
    }
    panic!("no run was cut off in the middle of the message");
}

/// More than one transaction holds: wherever they end, the next run goes on.
#[test]
fn a_long_change_that_is_cut_off_goes_on() {
    let changed = || {
        let mut fake = account();
        fake.mail[0].keywords = (0..450).map(|n| format!("w{n:03}")).collect();
        fake.mail[0].folders = vec!["work".into(), "deep".into()];
        fake
    };
    let sent = Arc::new(AtomicUsize::new(0));
    // The first of these is not cut off, and says how many there are.
    let (mut at, mut most) = (usize::MAX, 0);
    loop {
        for cut in [Cut::Before, Cut::After] {
            let site = Site::new();
            let fake = RefCell::new(account());
            fake.borrow_mut().mail[0].keywords = (0..250).map(|n| format!("o{n:03}")).collect();
            open(&site);
            copy(&site, &fake).unwrap();
            *fake.borrow_mut() = changed();
            let counted = sent.clone();
            sent.store(0, Ordering::SeqCst);
            // The run ends there, as it may not wait.
            let relay = Relay::with(&site.run, Role::Copy, move |_| {
                (counted.fetch_add(1, Ordering::SeqCst) == at).then_some(cut)
            });
            open(&site);
            let _ = copy_by(&site, &relay.run(), &fake, 0);
            if at == usize::MAX {
                most = sent.load(Ordering::SeqCst);
            }
            let messages = here(&site);
            assert!(!messages["m1"].0.is_empty(), "{at}");
            open(&site);
            let count = copy(&site, &fake).unwrap();
            assert_eq!((count.here, count.less), (4, 0), "{at}");
            assert_eq!(here(&site), those(&fake.borrow()), "{at}");
        }
        at = at.wrapping_add(1);
        if at == most {
            break;
        }
    }
    // 700 flags and three folders are four, beside those that say how far
    // it is and keep the report.
    assert!(most > 4 + 2, "{most}");
}

/// The report says it of one that differs since, and only then.
#[test]
fn a_message_that_was_changed_on_both_sides_stays_as_it_is_here() {
    let site = Site::new();
    let fake = RefCell::new(account());
    open(&site);
    copy(&site, &fake).unwrap();
    for id in ["m1", "m2", "m3"] {
        change(&site, id, json!({"keywords/$flagged": true}));
    }
    {
        let mut fake = fake.borrow_mut();
        let two = &mut fake.mail[..2];
        // The same as here, and something else.
        two[0].keywords.push("$flagged".into());
        two[1].keywords.push("late".into());
    }
    let before = here(&site);
    open(&site);
    let count = copy(&site, &fake).unwrap();
    assert_eq!((count.here, count.less), (4, 1));
    assert_eq!(here(&site), before);
    let text = report(&site);
    let lines: Vec<_> = text
        .lines()
        .filter(|one| one.contains("message \""))
        .collect();
    assert_eq!(lines.len(), 1, "{text}");
    let said = "is another way there, and was changed here since it was copied: it stays so";
    assert!(
        lines[0].contains("message \"m2\"") && lines[0].ends_with(said),
        "{text}"
    );
}

/// But not if the owner put it somewhere else in between.
#[test]
fn a_message_leaves_the_inbox_for_its_folder_once_that_is_listed() {
    let site = Site::new();
    let mut fake = account();
    for id in ["n1", "n2", "n3"] {
        fake.mail.push(Mail {
            folders: vec!["late".into()],
            ..mail(id, 2_000)
        });
    }
    let fake = RefCell::new(fake);
    open(&site);
    assert_eq!(copy(&site, &fake).unwrap().less, 3);
    let inbox = (vec!["Eingang".to_owned()], vec!["$seen".to_owned()]);
    for id in ["n1", "n2", "n3"] {
        assert_eq!(here(&site)[id], inbox);
    }
    let mine = folder(&site, "Mine");
    change(&site, "n2", json!({"mailboxIds": {mine.as_str(): true}}));
    let late = there("late", "Late", None, None);
    fake.borrow_mut().folders.push(late);
    open(&site);
    assert_eq!(copy(&site, &fake).unwrap().less, 1);
    assert_eq!(state(&site).0, "complete, see the report");
    let all = here(&site);
    assert_eq!(all["n1"].0, ["Late"]);
    assert_eq!(all["n2"].0, ["Mine"]);
    assert_eq!(all["n3"].0, ["Late"]);
}

/// The owner deletes a folder here.
pub(super) fn delete(site: &Site, name: &str) {
    let every = ask(
        site.service(),
        &site.password,
        "Mailbox/get",
        json!({"ids": null}),
    );
    let mut every = every["list"].as_array().unwrap().iter();
    let one = every.find(|one| one["name"] == json!(name)).unwrap();
    let gone = json!({"destroy": [one["id"].clone()]});
    let gone = ask(site.service(), &site.password, "Mailbox/set", gone);
    assert!(gone["notDestroyed"].is_null(), "{gone:?}");
}

/// Each folder here and the one it is in.
pub(super) fn tree(site: &Site) -> Vec<(String, Option<String>)> {
    let outer = |one: &Json| one[0].as_str().map(str::to_owned);
    let all = folders(site).into_iter();
    all.map(|(name, one)| (name, outer(&one))).collect()
}

/// Whatever comes into it there. New mail goes to the nearest one around it,
/// and what is here already stays where it is.
#[test]
fn a_folder_that_was_deleted_here_is_never_made_again() {
    let site = Site::new();
    let mut fake = account();
    for name in ["Note", "Other", "Outer"] {
        fake.folders.push(there(name, name, None, None));
    }
    let fake = RefCell::new(fake);
    open(&site);
    copy(&site, &fake).unwrap();
    let in_one = |name: &str| (name.to_owned(), None);
    let below = |name: &str, outer: &str| (name.to_owned(), Some(outer.to_owned()));
    let mine = folder(&site, "Mine");
    let gone = json!({"destroy": [id_of(&site, "m4")]});
    let gone = set(&site, &site.password, gone);
    assert_eq!(gone["destroyed"].as_array().unwrap().len(), 1);
    for id in ["m1", "m2"] {
        change(&site, id, json!({"mailboxIds": {mine.as_str(): true}}));
    }
    for name in ["Deep", "Outer", "Note", "Other"] {
        delete(&site, name);
    }
    let run = || {
        open(&site);
        let count = copy(&site, &fake).unwrap();
        (count, report(&site), tree(&site))
    };
    // The line that says what came of a folder.
    let is_said = |text: &str, name: &str, count: u64, near: &str| {
        let line = format!(
            "the folder {name:?} was deleted here, and is not made again: {count} messages that \
             are in it there are elsewhere here, and what is new in it goes to {near}\n"
        );
        assert_eq!(text.matches(&line).count(), 1, "{line}{text}");
    };
    let (count, text, now) = run();
    assert_eq!((count.here, count.deleted, count.less), (3, 1, 0), "{text}");
    assert_eq!(state(&site).0, "complete");
    let left = [
        in_one("Eingang"),
        in_one("Mine"),
        below("Spam", "Eingang"),
        in_one("Work"),
    ];
    assert_eq!(now, left);
    is_said(&text, "Deep", 1, "\"Work\"");
    for name in ["Outer", "Note", "Other"] {
        is_said(&text, name, 0, "the inbox");
    }

    // New mail comes into two of them and into a new one in the third. An
    // old message goes into one of them there, and so does one that was
    // changed here.
    {
        let mut fake = fake.borrow_mut();
        let lower = there("lower", "Lower", Some("Outer"), None);
        fake.folders.push(lower);
        for (id, folders) in [
            ("m6", vec!["lower"]),
            ("m7", vec!["Outer"]),
            ("m8", vec!["deep"]),
            ("m9", vec!["deep", "Outer", "spam"]),
        ] {
            fake.mail.push(Mail {
                folders: folders.into_iter().map(str::to_owned).collect(),
                ..mail(id, 2_000)
            });
        }
        for one in fake.mail.iter_mut() {
            match &*one.id {
                "m1" => one.folders = vec!["Other".into()],
                "m3" => {
                    one.folders = vec!["Note".into()];
                    one.keywords = vec!["$flagged".into()];
                }
                _ => {}
            }
        }
    }
    for _ in 0..2 {
        let (count, text, now) = run();
        assert_eq!((count.here, count.deleted, count.less), (7, 1, 0), "{text}");
        let expected = [
            in_one("Eingang"),
            in_one("Lower"),
            in_one("Mine"),
            below("Spam", "Eingang"),
            in_one("Work"),
        ];
        assert_eq!(now, expected, "{text}");
        is_said(&text, "Deep", 3, "\"Work\"");
        is_said(&text, "Outer", 2, "the inbox");
        is_said(&text, "Note", 1, "the inbox");
        is_said(&text, "Other", 1, "the inbox");
        let all = here(&site);
        let is_in = |id: &str| all[id].0.join(" ");
        let places = ["m1", "m2", "m3", "m6", "m7", "m8", "m9"].map(is_in);
        let expected = [
            "Mine", "Mine", "Eingang", "Lower", "Eingang", "Work", "Spam",
        ];
        assert_eq!(places, expected, "{text}");
        assert_eq!(all["m3"].1, ["$flagged"]);
    }
}

/// What the owner moved out of a folder that they deleted then does not bring
/// that back, and what is new in it is made there.
#[test]
fn a_folder_that_was_moved_here_needs_none_of_those_around_it_there() {
    let site = Site::new();
    let mut fake = account();
    fake.folders.push(there("outer", "Outer", None, None));
    fake.folders
        .push(there("child", "Child", Some("outer"), None));
    let fake = RefCell::new(fake);
    open(&site);
    copy(&site, &fake).unwrap();
    open(&site);
    let child = folder_id(&site, "Child").unwrap();
    assert!(edit(&site, &child, &Edit::Outer(None)));
    delete(&site, "Outer");
    {
        let mut fake = fake.borrow_mut();
        fake.folders
            .push(there("last", "Last", Some("child"), None));
        for (id, folder) in [("m6", "child"), ("m7", "last")] {
            fake.mail.push(Mail {
                folders: vec![folder.into()],
                ..mail(id, 2_000)
            });
        }
    }
    for _ in 0..2 {
        open(&site);
        copy(&site, &fake).unwrap();
        let (text, now) = (report(&site), tree(&site));
        assert!(!now.iter().any(|one| one.0 == "Outer"), "{now:?} {text}");
        assert!(now.contains(&("Child".into(), None)), "{now:?} {text}");
        let last = ("Last".to_owned(), Some("Child".to_owned()));
        assert!(now.contains(&last), "{now:?} {text}");
        let all = here(&site);
        assert_eq!(all["m6"].0, ["Child"], "{text}");
        assert_eq!(all["m7"].0, ["Last"], "{text}");
    }
}

/// The name that it has there is free, as it never comes here.
#[test]
fn a_folder_that_was_deleted_here_takes_no_name_from_another() {
    let site = Site::new();
    let mut fake = Fake::default();
    for (id, name) in [("one", "One"), ("away", "Away")] {
        fake.folders.push(there(id, name, None, None));
    }
    let fake = RefCell::new(fake);
    open(&site);
    copy(&site, &fake).unwrap();
    delete(&site, "Away");
    folder(&site, "Taken");
    let one = folder_id(&site, "One");
    for (id, name) in [("one", "Taken"), ("away", "One")] {
        let mut fake = fake.borrow_mut();
        let mut all = fake.folders.iter_mut();
        *all.find(|one| one["id"] == json!(id)).unwrap() = there(id, name, None, None);
    }
    for _ in 0..2 {
        open(&site);
        copy(&site, &fake).unwrap();
        assert_eq!(folder_id(&site, "One"), one, "{:?}", tree(&site));
    }
}

/// All that a person can do with a message here, against all that can happen
/// to it there.
#[test]
fn a_message_is_as_the_one_side_says_that_changed_it() {
    const HERE: &[&str] = &["nothing", "flag", "same", "move", "folder", "delete"];
    const THERE: &[&str] = &[
        "nothing",
        "flag",
        "move",
        "lost",
        "unlisted",
        "unplaced",
        "unflagged",
        "gone",
    ];
    let site = Site::new();
    let mut fake = Fake::default();
    fake.folders.push(trash());
    for id in ["b", "lost"] {
        fake.folders.push(there(id, id, None, None));
    }
    let mut all = Vec::new();
    for by_here in HERE {
        for by_there in THERE {
            let id = format!("{by_here}-{by_there}");
            let own = format!("f-{id}");
            fake.folders.push(there(&own, &own, None, None));
            fake.mail.push(Mail {
                folders: vec![own.clone()],
                ..mail(&id, 1_000)
            });
            all.push((*by_here, *by_there, id, own));
        }
    }
    let fake = RefCell::new(fake);
    open(&site);
    assert_eq!(copy(&site, &fake).unwrap().less, 0);

    delete(&site, "lost");
    let mine = folder(&site, "Mine");
    for (by_here, by_there, id, own) in &all {
        let away = json!({"mailboxIds": {mine.as_str(): true}});
        match *by_here {
            "nothing" => {}
            "flag" => change(&site, id, json!({"keywords/$seen": null})),
            "same" => change(&site, id, json!({"keywords/$flagged": true})),
            "move" => change(&site, id, away),
            "folder" => {
                change(&site, id, away);
                delete(&site, own);
            }
            _ => {
                let gone = json!({"destroy": [id_of(&site, id)]});
                let gone = set(&site, &site.password, gone);
                assert_eq!(gone["destroyed"].as_array().unwrap().len(), 1);
            }
        }
        let mut fake = fake.borrow_mut();
        let at = fake.mail.iter().position(|one| one.id == *id).unwrap();
        let one = &mut fake.mail[at];
        let marked = || vec!["$seen".to_owned(), "$flagged".to_owned()];
        match *by_there {
            "nothing" => {}
            "flag" => one.keywords = marked(),
            "move" => one.folders = vec!["b".into()],
            "lost" => one.folders = vec!["lost".into()],
            "unlisted" => (one.folders, one.keywords) = (vec!["nowhere".into()], marked()),
            "unplaced" => one.wrong = vec![("mailboxIds", "null".into())],
            "unflagged" => {
                one.folders = vec!["b".into()];
                one.wrong = vec![("keywords", "7".into())];
            }
            _ => drop(fake.mail.remove(at)),
        }
    }
    let before = here(&site);
    for _ in 0..2 {
        open(&site);
        copy(&site, &fake).unwrap();
        let (now, text) = (here(&site), report(&site));
        for (by_here, by_there, id, own) in &all {
            let old = before.get(id);
            assert_eq!(old.is_none(), *by_here == "delete");
            if *by_here != "nothing" {
                assert_eq!(now.get(id), old, "{id}");
            } else {
                let place = match *by_there {
                    "move" | "unflagged" => "b",
                    "gone" => "Trash",
                    _ => own,
                };
                let mut flags = vec!["$seen".to_owned()];
                if matches!(*by_there, "flag" | "unlisted") {
                    flags.insert(0, "$flagged".into());
                }
                assert_eq!(now[id], (vec![place.to_owned()], flags), "{id}");
            }
            // Only what is another way there and here is named.
            let is_named = !matches!(
                (*by_here, *by_there),
                (_, "nothing")
                    | ("delete", _)
                    | ("same", "flag")
                    | ("nothing", "flag" | "move" | "gone")
                    | ("nothing" | "move" | "folder", "lost")
            );
            let name = format!("message {id:?}");
            assert_eq!(text.contains(&name), is_named, "{id}: {text}");
        }
    }
}

/// A server that has lost its folders, or gives a list of some, takes no
/// message here out of its folder.
#[test]
fn a_server_that_forgets_its_folders_moves_nothing() {
    let site = Site::new();
    let fake = RefCell::new(account());
    open(&site);
    copy(&site, &fake).unwrap();
    let before = here(&site);
    let all = std::mem::take(&mut fake.borrow_mut().folders);
    for left in [0, 1] {
        fake.borrow_mut().folders = all[..left].to_vec();
        open(&site);
        copy(&site, &fake).unwrap();
        assert_eq!(here(&site), before, "{left}");
    }
    fake.borrow_mut().folders = all;
    open(&site);
    assert_eq!(copy(&site, &fake).unwrap().less, 0);
    assert_eq!(here(&site), before);
}

/// More of them than one change takes, one of which the list does not have.
#[test]
fn a_message_gets_all_folders_that_are_known_though_one_is_not() {
    let site = Site::new();
    let mut fake = account();
    let many: Vec<_> = (0..230).map(|n| format!("f{n:03}")).collect();
    fake.folders
        .extend(many.iter().map(|id| there(id, id, None, None)));
    fake.mail[0].folders = many.clone();
    fake.mail[0].folders.push("late".into());
    fake.mail[1].folders = vec!["work".into(), "f000".into(), "late".into()];
    let fake = RefCell::new(fake);
    open(&site);
    assert_eq!(copy(&site, &fake).unwrap().less, 2);
    let text = report(&site);
    assert_eq!(here(&site)["m1"].0, many, "{text}");
    // It leaves none of those that it has, and comes into those it has not.
    fake.borrow_mut().mail[1].folders = vec!["f001".into(), "late".into()];
    open(&site);
    copy(&site, &fake).unwrap();
    let mut two = here(&site)["m2"].0.clone();
    two.sort();
    assert_eq!(two, ["Work", "f000", "f001"]);
    // With the whole list it is as it is there.
    let late = there("late", "Late", None, None);
    fake.borrow_mut().folders.push(late);
    open(&site);
    assert_eq!(copy(&site, &fake).unwrap().less, 0);
    let all = here(&site);
    assert_eq!(all["m1"].0.len(), 231);
    let mut two = all["m2"].0.clone();
    two.sort();
    assert_eq!(two, ["Late", "f001"]);
}

fn trash() -> Json {
    there("trash", "Trash", None, Some("trash"))
}

/// An account with a Trash and so many messages in its inbox.
fn full(count: usize) -> Fake {
    let mut fake = Fake::default();
    fake.folders.push(trash());
    let mail = |n| mail(&format!("m{n:03}"), 1_000 + n as i64);
    fake.mail = (0..count).map(mail).collect();
    fake
}

/// How many messages the store says went to the Trash since the owner agreed.
pub(super) fn trashed(site: &Site) -> u64 {
    let mut owner = Owner::open(site.service().store, soon(), true).unwrap();
    owner.copied(ALICE).unwrap().unwrap().trashed
}

/// Copy again as the command does it.
fn again(site: &Site, run: &Path, fake: &RefCell<Fake>, agreed: u64) -> Result<Count, Halt> {
    open_agreed(site, SESSION, agreed);
    copy_calmly(site, run, fake, 0)
}

/// How many messages are in the Trash here. None is ever away.
fn in_trash(site: &Site, all: usize) -> usize {
    let messages = here(site);
    assert_eq!(messages.len(), all);
    let is_there = |one: &&Places| one.0 == ["Trash"];
    messages.values().filter(is_there).count()
}

/// Whatever the other server says, no message is away here, and only what it
/// surely deleted goes to the Trash.
#[test]
fn a_mistaken_server_takes_no_mail_away() {
    type Mistake = (
        &'static str,
        fn(&mut Fake),
        usize,
        &'static str,
        &'static str,
    );
    const ASKS: &str = "asks before moving to the Trash";
    const PART: &str = "not complete, see the report";
    const LESS: &str = "complete, see the report";
    const ODD: &str = "seem to be deleted there, and stay here";
    let cases: &[Mistake] = &[
        ("nothing", |_| {}, 0, "complete", "40 messages there"),
        ("empty", |fake| fake.mail.clear(), 0, ASKS, "--trash 40\n"),
        (
            "few",
            |fake| fake.mail.truncate(20),
            20,
            "complete",
            "20 of them out of",
        ),
        (
            "many",
            |fake| fake.mail.truncate(19),
            0,
            ASKS,
            "--trash 21\n",
        ),
        (
            "all are others",
            |fake| {
                for one in &mut fake.mail {
                    *one = mail(&format!("other-{}", one.id), one.received);
                }
            },
            0,
            ASKS,
            "--trash 40\n",
        ),
        (
            "the list ends early",
            |fake| fake.hidden = (30..40).map(|n| (format!("m{n:03}"), usize::MAX)).collect(),
            0,
            "complete",
            "40 messages there",
        ),
        (
            "it does not say what is gone",
            |fake| {
                fake.mail.truncate(30);
                fake.mute = true;
            },
            0,
            LESS,
            "did not say of 10 messages",
        ),
        (
            "it counts what it says is gone",
            |fake| {
                fake.mail.truncate(30);
                fake.total = Some("40");
            },
            0,
            PART,
            ODD,
        ),
        (
            "it counts fewer than it has",
            |fake| {
                fake.mail.truncate(30);
                fake.total = Some("0");
            },
            0,
            LESS,
            ODD,
        ),
        (
            "it gives no number",
            |fake| {
                fake.mail.truncate(30);
                fake.total = Some("null");
            },
            0,
            PART,
            "did not say how many messages there are",
        ),
    ];
    for (name, mistake, moved, ended, line) in cases {
        let site = Site::new();
        let fake = RefCell::new(full(40));
        open(&site);
        assert_eq!(copy(&site, &fake).unwrap().here, 40);
        mistake(&mut fake.borrow_mut());
        for _ in 0..2 {
            again(&site, &site.run, &fake, 0).unwrap();
            let left = if *name == "all are others" { 80 } else { 40 };
            assert_eq!(in_trash(&site, left), *moved, "{name}");
            let text = report(&site);
            assert_eq!(state(&site).0, *ended, "{name}: {text}");
            if trashed(&site) == 0 || *moved == 0 {
                assert!(text.contains(line), "{name}: {text}");
            }
        }
        assert_eq!(trashed(&site), *moved as u64, "{name}");
        // It was one, and is no more: all is as it was.
        *fake.borrow_mut() = full(40);
        again(&site, &site.run, &fake, 0).unwrap();
        if *name != "all are others" {
            assert_eq!(in_trash(&site, 40), 0, "{name}");
            assert_eq!(here(&site), those(&fake.borrow()), "{name}");
        }
    }

    // Another account at the same address is none that is copied here.
    let site = Site::new();
    let fake = RefCell::new(full(3));
    open(&site);
    copy(&site, &fake).unwrap();
    fake.borrow_mut().account = "another".into();
    fake.borrow_mut().mail.clear();
    let halt = again(&site, &site.run, &fake, u64::MAX);
    assert_eq!(halt, Err(Halt::Store(Error::Conflict)));
    assert_eq!(in_trash(&site, 3), 0);
}

/// A few in each run come to the same as many in one, and the owner's word
/// begins the sum anew.
#[test]
fn the_brake_counts_over_all_runs_until_the_owner_agrees() {
    let site = Site::new();
    let fake = RefCell::new(full(60));
    open(&site);
    copy(&site, &fake).unwrap();
    // What is there, what the owner agrees to, what is in the Trash then,
    // the sum, and whether it asks.
    for (left, agreed, lies, sum, asks) in [
        (52, 0, 8, 8, false),
        (52, 0, 8, 8, false),
        (44, 0, 16, 16, false),
        (36, 0, 16, 16, true),
        (36, 7, 16, 16, true),
        (36, 8, 24, 0, false),
        (16, 0, 44, 20, false),
        (15, 0, 44, 20, true),
        (14, 1, 44, 20, true),
        (14, 100, 46, 0, false),
        // Those that lie there already need no move.
        (14, 0, 46, 0, false),
    ] {
        fake.borrow_mut().mail.truncate(left);
        again(&site, &site.run, &fake, agreed).unwrap();
        let text = report(&site);
        assert_eq!(in_trash(&site, 60), lies, "{left} {agreed}: {text}");
        assert_eq!(trashed(&site), sum, "{left} {agreed}: {text}");
        let state = state(&site).0;
        assert_eq!(state == "asks before moving to the Trash", asks, "{state}");
        if asks {
            let goes = 60 - lies - left;
            let line = format!("- {goes} of them out of \"Inbox\"\n");
            assert!(text.contains(&line), "{text}");
            let line = format!("repeat account-copy with --trash {goes}\n");
            assert!(text.contains(&line), "{text}");
            assert!(text.contains("compare these folders in td-mail"), "{text}");
        }
    }
}

/// What interrupts a run on the way to the Trash.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Pause {
    /// The clock is wrong for a while, and the same run goes on.
    Clock,
    /// The owner gives the same command again, or stops it before that.
    Again,
    Stop,
    /// The store loses the connection at a transaction, and the same run goes
    /// on, or its process ends there.
    Lost(Cut),
    Ends(Cut),
}

const PAUSES: &[Pause] = &[
    Pause::Clock,
    Pause::Again,
    Pause::Stop,
    Pause::Lost(Cut::Before),
    Pause::Lost(Cut::After),
    Pause::Ends(Cut::Before),
    Pause::Ends(Cut::After),
];

/// More is deleted there while a run is interrupted, before each of its
/// steps: no more goes than may without the owner's word, or than the owner
/// agreed to beside that, and the count is never less than what went.
#[test]
fn no_interruption_lets_more_go_to_the_trash_than_may() {
    each_pause(5);
}

/// The same before every step.
#[test]
#[ignore = "takes minutes"]
fn no_interruption_lets_more_go_to_the_trash_than_may_at_any_step() {
    each_pause(1);
}

fn each_pause(every: usize) {
    // How many are there after each deletion, and what the owner agreed to.
    const CASES: &[([usize; 2], u64)] = &[([50, 38], 0), ([30, 5], 30)];
    let most = one_pause([50, 38], 0, Pause::Clock, usize::MAX);
    assert!(most > 10, "{most}");
    // More goes in the other case, and takes more steps.
    let most = most.max(one_pause([30, 5], 30, Pause::Clock, usize::MAX));
    println!("{most} steps");
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| loop {
                let case = next.fetch_add(1, Ordering::SeqCst);
                let (kind, step) = (case / most, case % most);
                let Some((left, agreed)) = CASES.get(kind / PAUSES.len()) else {
                    return;
                };
                if (kind + step) % every == 0 {
                    one_pause(*left, *agreed, PAUSES[kind % PAUSES.len()], step);
                }
            });
        }
    });
}

fn one_pause(left: [usize; 2], agreed: u64, pause: Pause, at: usize) -> usize {
    let what = format!("{pause:?} before step {at}, agreed {agreed}");
    let site = Arc::new(Site::new());
    let fake = RefCell::new(full(60));
    open(&site);
    copy(&site, &fake).unwrap();
    fake.borrow_mut().mail.truncate(left[0]);
    let (steps, bad) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let relay = {
        let (run, site) = (site.run.clone(), site.clone());
        let (steps, bad) = (steps.clone(), bad.clone());
        let act = move |step| {
            steps.fetch_add(1, Ordering::SeqCst);
            if step != at {
                return;
            }
            match pause {
                Pause::Clock => bad.store(true, Ordering::SeqCst),
                Pause::Again => open(&site),
                Pause::Stop => {
                    let mut owner = Owner::open(site.service().store, soon(), true).unwrap();
                    owner.close_copy(ALICE).unwrap();
                }
                Pause::Lost(_) | Pause::Ends(_) => {}
            }
        };
        let fate = move |before| match pause {
            Pause::Lost(cut) | Pause::Ends(cut) => (before == at).then_some(cut),
            _ => None,
        };
        Relay::between(&run, Role::Copy, fate, act)
    };
    let counted = Cell::new(0);
    let more = || {
        let now = trashed(&site);
        assert!(now >= in_trash(&site, 60).saturating_sub(agreed as usize) as u64);
        counted.set(now);
        fake.borrow_mut().mail.truncate(left[1]);
    };
    open_agreed(&site, SESSION, agreed);
    let done = match pause {
        Pause::Ends(_) => copy_by(&site, &relay.run(), &fake, 0),
        _ => copy_through(&site, &relay.run(), &fake, false, &bad, &more),
    };
    relay.rest();
    let steps = steps.load(Ordering::SeqCst);
    let may_end = match pause {
        Pause::Again | Pause::Stop => done == Err(Halt::Closed),
        Pause::Ends(_) => done.is_err(),
        Pause::Clock | Pause::Lost(_) => false,
    };
    if may_end {
        more();
        again(&site, &site.run, &fake, 0).unwrap();
    } else {
        done.expect(&what);
    }
    let (lies, text) = (in_trash(&site, 60), report(&site));
    assert!(lies <= 20 + agreed as usize, "{what}: {lies} {text}");
    let sum = trashed(&site) as usize;
    assert!(sum + agreed as usize >= lies, "{what}: {sum} {lies}");
    assert!(sum as u64 >= counted.get() || agreed > 0, "{what}: {sum}");
    steps
}

/// Of a large account one in twenty may go.
#[test]
fn the_share_grows_with_the_account() {
    for (left, moved) in [(475, 25), (474, 0)] {
        let site = Site::new();
        let fake = RefCell::new(full(500));
        open(&site);
        copy(&site, &fake).unwrap();
        fake.borrow_mut().mail.truncate(left);
        again(&site, &site.run, &fake, 0).unwrap();
        assert_eq!(in_trash(&site, 500), moved, "{left}");
    }
}

/// What is long gone there makes no share larger.
#[test]
fn the_share_is_one_of_what_was_still_there() {
    let site = Site::new();
    let fake = RefCell::new(full(500));
    open(&site);
    copy(&site, &fake).unwrap();
    fake.borrow_mut().mail.truncate(24);
    again(&site, &site.run, &fake, 476).unwrap();
    assert_eq!((in_trash(&site, 500), trashed(&site)), (476, 0));
    // One in twenty of 500 would be all of these.
    fake.borrow_mut().mail.clear();
    again(&site, &site.run, &fake, 0).unwrap();
    assert_eq!(in_trash(&site, 500), 476);
    let text = report(&site);
    assert!(text.contains("--trash 24\n"), "{text}");
}

/// Of those that would go, some are changed here before they do.
#[test]
fn the_report_names_the_folders_of_what_went_to_the_trash() {
    let mut steps = 0;
    let mut seen = BTreeSet::new();
    let mut at = usize::MAX;
    while at == usize::MAX || at < steps {
        let site = Arc::new(Site::new());
        let mut fake = full(6);
        fake.folders.push(there("work", "Work", None, None));
        for one in &mut fake.mail[..3] {
            one.folders = vec!["work".into()];
        }
        let fake = RefCell::new(fake);
        open(&site);
        copy(&site, &fake).unwrap();
        fake.borrow_mut().mail.clear();
        let (count, own) = (Arc::new(AtomicUsize::new(0)), site.clone());
        let relay = {
            let count = count.clone();
            let act = move |step| {
                count.fetch_add(1, Ordering::SeqCst);
                if step == at {
                    for id in ["m000", "m001", "m002", "m005"] {
                        change(&own, id, json!({"keywords/$flagged": true}));
                    }
                }
            };
            Relay::between(&site.run, Role::Copy, |_| None, act)
        };
        again(&site, &relay.run(), &fake, 0).unwrap();
        relay.rest();
        steps = steps.max(count.load(Ordering::SeqCst));
        let text = report(&site);
        // Those that were in the Trash by then only got a flag there.
        let lies = in_trash(&site, 6);
        let line = format!("{lies} messages were deleted there, and went to the Trash here\n");
        assert_eq!(text.contains(&line), lies > 0, "{at}: {text}");
        let named = text.lines().filter_map(|line| {
            let (count, folder) = line.strip_prefix("- ")?.split_once(" of them out of ")?;
            Some((folder.to_owned(), count.parse::<usize>().unwrap()))
        });
        let named: Vec<_> = named.collect();
        let sum: usize = named.iter().map(|(_, count)| count).sum();
        assert_eq!(sum, lies, "{at}: {text}");
        assert!(named.iter().all(|(_, count)| *count > 0), "{at}: {text}");
        seen.insert(lies);
        at = at.wrapping_add(1);
    }
    assert!(seen.contains(&2) && seen.contains(&6), "{seen:?}");
}

/// How many more may go to the Trash as the owner agreed, while the run goes
/// on.
fn agreed_yet(site: &Site) -> Option<u64> {
    let mut db = connect(&site.mail, &site.run, Role::Copy, &site.budget);
    let args = [Value::Bytes(ALICE.as_bytes()), Value::Uint(store_run(site))];
    let args = args.map(Arg::Value);
    let read = |db: &mut Writer<'_, RoleSocket>| {
        td_mta_schema::snapshot::singleton(db, "copy_trash", &args, |row| match row.get(1) {
            Some(Value::Uint(agreed)) => Ok(agreed),
            _ => panic!("a number"),
        })
    };
    let agreed = td_mta_schema::snapshot::service(&mut db, 5000, &site.epoch, read);
    agreed.ok().flatten()
}

/// The Trash is one no more once the first of two requests' messages are
/// counted: the others are not, as none of them can go.
#[test]
fn nothing_is_counted_for_a_trash_that_is_gone() {
    let site = Arc::new(Site::new());
    let fake = RefCell::new(full(300));
    open(&site);
    copy(&site, &fake).unwrap();
    let before = here(&site);
    fake.borrow_mut().mail.clear();
    let left = Arc::new(Mutex::new(300));
    let id = folder_id(&site, "Trash").unwrap();
    let relay = {
        let (site, left, run) = (site.clone(), left.clone(), site.run.clone());
        let act = move |_| {
            let mut left = left.lock().unwrap();
            if let Some(now) = agreed_yet(&site) {
                if *left == 300 && now < 300 {
                    edit(&site, &id, &Edit::Plain);
                }
                *left = now;
            }
        };
        Relay::between(&run, Role::Copy, |_| None, act)
    };
    again(&site, &relay.run(), &fake, 300).unwrap();
    relay.rest();
    assert_eq!(here(&site), before);
    assert_eq!(*left.lock().unwrap(), 300 - 256);
    assert_eq!(state(&site).0, "complete, see the report");
    let text = report(&site);
    let away = "was deleted there, and the Trash here is not there any more: it stays\n";
    assert_eq!(text.matches(away).count(), 300, "{text}");
    assert!(!text.contains("went to the Trash here"), "{text}");
}

/// The other server may be small: it is not asked about more messages once
/// all that go are gone.
#[test]
fn nothing_is_asked_there_after_the_last_message_went_to_the_trash() {
    let site = Site::new();
    let fake = RefCell::new(full(600));
    let asked = |agreed| {
        let before = fake.borrow().asked;
        again(&site, &site.run, &fake, agreed).unwrap();
        fake.borrow().asked - before
    };
    asked(0);
    // They are among the first that it is asked about.
    fake.borrow_mut().mail.drain(..5);
    let with = asked(0);
    assert_eq!(in_trash(&site, 600), 5);
    // The next run only counts them, and this one asked once more.
    let after = asked(0);
    assert_eq!(with, after + 1);
}

/// Somebody empties the Trash there, which is no more than an ordinary
/// clean-up.
#[test]
fn an_emptied_trash_there_asks_nobody() {
    let site = Site::new();
    let mut fake = full(60);
    for one in &mut fake.mail[..50] {
        one.folders = vec!["trash".into()];
    }
    let fake = RefCell::new(fake);
    open(&site);
    copy(&site, &fake).unwrap();
    // One of them has two folders, so it does move.
    fake.borrow_mut().mail[0].folders.push("in".into());
    again(&site, &site.run, &fake, 0).unwrap();
    assert_eq!(in_trash(&site, 60), 49);
    fake.borrow_mut().mail.drain(..50);
    again(&site, &site.run, &fake, 0).unwrap();
    assert_eq!(in_trash(&site, 60), 50);
    assert_eq!((state(&site).0.as_str(), trashed(&site)), ("complete", 1));
    let text = report(&site);
    let line = "49 messages that were deleted there are in the Trash here already\n";
    assert!(text.contains(line), "{text}");
}

/// The Trash is the folder with that role, whatever its name, and none is
/// made for this.
#[test]
fn a_message_stays_where_no_folder_is_the_trash() {
    let site = Site::new();
    let mut fake = full(3);
    fake.folders.retain(|one| one["id"] != json!("trash"));
    let fake = RefCell::new(fake);
    open(&site);
    copy(&site, &fake).unwrap();
    let before = here(&site);
    fake.borrow_mut().mail.clear();
    for _ in 0..2 {
        again(&site, &site.run, &fake, 100).unwrap();
        assert_eq!(here(&site), before);
        assert_eq!(state(&site).0, "complete, see the report");
        let text = report(&site);
        assert!(
            text.contains("no folder here has the role of the Trash"),
            "{text}"
        );
    }
    let weg = there("trash", "Weg", None, Some("trash"));
    fake.borrow_mut().folders.push(weg);
    again(&site, &site.run, &fake, 0).unwrap();
    assert!(here(&site).values().all(|one| one.0 == ["Weg"]));
}

/// A folder is deleted there, with its mail or after that was moved.
#[test]
fn a_folder_that_was_deleted_there_stays_and_is_named() {
    let site = Site::new();
    let mut fake = account();
    fake.folders.push(trash());
    let fake = RefCell::new(fake);
    open(&site);
    copy(&site, &fake).unwrap();
    let before = tree(&site);
    {
        let mut fake = fake.borrow_mut();
        let gone = ["deep", "work"];
        fake.folders
            .retain(|one| !gone.contains(&one["id"].as_str().unwrap()));
        fake.mail.retain(|one| one.id != "m2");
    }
    for _ in 0..2 {
        again(&site, &site.run, &fake, 0).unwrap();
        assert_eq!(tree(&site), before);
        assert_eq!(here(&site)["m2"].0, ["Trash"]);
        let text = report(&site);
        let lines = text
            .lines()
            .filter(|line| line.contains("were deleted there, and stay"));
        let lines: Vec<_> = lines.collect();
        let either = |names| format!("2 folders were deleted there, and stay here: {names}");
        assert_eq!(lines.len(), 1, "{text}");
        assert!(
            lines[0] == either("\"Deep\", \"Work\"") || lines[0] == either("\"Work\", \"Deep\""),
            "{text}"
        );
    }
}

/// Its folder was deleted here meanwhile, so it goes where new mail of that
/// folder goes, and not on lying in the Trash.
#[test]
fn a_message_that_is_there_again_leaves_the_trash_though_its_folder_is_gone() {
    let site = Site::new();
    let mut fake = account();
    fake.folders.push(trash());
    fake.folders.push(there("up", "Up", None, None));
    fake.folders.push(there("low", "Low", Some("up"), None));
    fake.mail = ["m2", "m8"].map(|id| mail(id, 1_500)).into();
    fake.mail[1].folders = vec!["low".into()];
    let fake = RefCell::new(fake);
    let go = || again(&site, &site.run, &fake, 0).unwrap();
    open(&site);
    go();
    let all = std::mem::take(&mut fake.borrow_mut().mail);
    go();
    assert_eq!(here(&site)["m8"].0, ["Trash"]);
    delete(&site, "Low");
    fake.borrow_mut().mail = all;
    for _ in 0..2 {
        go();
        let (now, text) = (here(&site), report(&site));
        assert_eq!(now["m8"].0, ["Up"], "{text}");
        assert_ne!(now["m2"].0, ["Trash"], "{text}");
    }
    // What the owner put there stays there.
    let bin = folder_id(&site, "Trash").unwrap();
    change(&site, "m2", json!({"mailboxIds": {bin.as_str(): true}}));
    fake.borrow_mut().mail[0].folders = vec!["low".into()];
    go();
    assert_eq!(here(&site)["m2"].0, ["Trash"]);
}

/// A folder is the same one as long as its id is, whatever its name and
/// place: none is deleted there and none is new.
#[test]
fn a_folder_that_was_renamed_there_is_the_same_one_here() {
    let site = Site::new();
    let mut fake = account();
    fake.folders.push(trash());
    let fake = RefCell::new(fake);
    open(&site);
    copy(&site, &fake).unwrap();
    let ids = || {
        let every = json!({"ids": null});
        let every = ask(site.service(), &site.password, "Mailbox/get", every);
        let every = every["list"].as_array().unwrap().iter();
        let id = |one: &Json| {
            let text = |field: &str| one[field].as_str().unwrap().to_owned();
            (text("name"), text("id"))
        };
        every.map(id).collect::<BTreeMap<_, _>>()
    };
    let before = ids();
    let mails = here(&site);
    for one in &mut fake.borrow_mut().folders {
        // One alone, one that also moves to the top, and one with a role.
        *one = match one["id"].as_str().unwrap() {
            "work" => there("work", "Labour", None, None),
            "deep" => there("deep", "Work", None, None),
            "trash" => there("trash", "Bin", None, Some("trash")),
            _ => continue,
        };
    }
    for _ in 0..2 {
        assert_eq!(again(&site, &site.run, &fake, 0).unwrap().less, 0);
        let now = ids();
        assert_eq!(now.len(), before.len());
        for (old, new) in [("Work", "Labour"), ("Deep", "Work"), ("Trash", "Bin")] {
            assert_eq!(now[new], before[old], "{old}");
        }
        assert!(!report(&site).contains("deleted there"));
        assert_eq!(here(&site), those(&fake.borrow()));
        assert_eq!(here(&site).len(), mails.len());
    }
}

/// Every transaction loses its connection once, before the store has it or
/// behind that: no message is away, and the sum is never too small.
#[test]
fn a_run_that_is_cut_off_on_the_way_to_the_trash_goes_on() {
    let sent = Arc::new(AtomicUsize::new(0));
    let (mut at, mut most) = (usize::MAX, 0);
    while at == usize::MAX || at < most {
        for cut in [Cut::Before, Cut::After] {
            let site = Site::new();
            let fake = RefCell::new(full(4));
            open(&site);
            copy(&site, &fake).unwrap();
            fake.borrow_mut().mail.truncate(1);
            sent.store(0, Ordering::SeqCst);
            let counted = sent.clone();
            // The run ends there, as it may not wait.
            let relay = Relay::with(&site.run, Role::Copy, move |_| {
                (counted.fetch_add(1, Ordering::SeqCst) == at).then_some(cut)
            });
            open(&site);
            let _ = copy_by(&site, &relay.run(), &fake, 0);
            if at == usize::MAX {
                most = sent.load(Ordering::SeqCst);
            }
            let moved = in_trash(&site, 4);
            assert!(trashed(&site) >= moved as u64, "{at}");
            let count = again(&site, &site.run, &fake, 0).unwrap();
            assert_eq!((count.here, count.less), (1, 0), "{at}");
            assert_eq!(in_trash(&site, 4), 3, "{at}");
            assert_eq!(state(&site).0, "complete", "{at}");
        }
        at = at.wrapping_add(1);
    }
    assert!(most > 5);
}

/// Copy only what is new there.
fn copy_new(site: &Site, run: &Path, fake: &RefCell<Fake>) -> Result<Count, Halt> {
    open(site);
    copy_so(site, run, fake, true)
}

/// Whoever uses the account here does not get back what they changed, and
/// nothing goes because it went there.
#[test]
fn behind_the_switch_only_new_messages_come() {
    let site = Site::new();
    let mut fake = account();
    fake.folders.push(trash());
    fake.folders.push(there("note", "Note", None, None));
    let fake = RefCell::new(fake);
    open(&site);
    copy(&site, &fake).unwrap();
    delete(&site, "Note");
    let mut before = here(&site);
    let mut folders = tree(&site);
    {
        let mut fake = fake.borrow_mut();
        fake.mail[1].keywords.push("late".into());
        fake.mail[1].folders = vec!["in".into(), "unused".into()];
        fake.mail.remove(2);
        fake.folders[1] = there("work", "Renamed", None, None);
        fake.folders.retain(|one| one["id"] != json!("deep"));
        for (id, name, outer, role) in [
            ("late", "Late", Some("outer"), None),
            ("outer", "Outer", None, None),
            // The role is that of another folder here, which keeps it.
            ("junk", "Junk", None, Some("junk")),
            ("unused", "Unused", None, None),
        ] {
            fake.folders.push(there(id, name, outer, role));
        }
        let mut spam = fake.folders.iter_mut();
        let spam = spam.find(|one| one["id"] == json!("spam"));
        *spam.unwrap() = there("spam", "Spam", None, None);
        for (id, folder) in [
            ("m6", "late"),
            ("m7", "in"),
            ("m8", "note"),
            ("m9", "work"),
            ("n1", "junk"),
        ] {
            fake.mail.push(Mail {
                folders: vec![folder.into()],
                ..mail(id, 2_000)
            });
        }
    }
    for (id, folder) in [
        ("m6", "Late"),
        ("m7", "Eingang"),
        // Its folder was deleted here.
        ("m8", "Eingang"),
        ("m9", "Work"),
        ("n1", "Junk"),
    ] {
        before.insert(id.into(), (vec![folder.into()], vec!["$seen".into()]));
    }
    folders.push(("Junk".into(), None));
    folders.push(("Late".into(), Some("Outer".into())));
    folders.push(("Outer".into(), None));
    folders.push(("Unused".into(), None));
    folders.sort_unstable();
    for (less, said) in [(1, "complete, see the report"), (0, "complete")] {
        let count = copy_new(&site, &site.run, &fake).unwrap();
        assert_eq!((count.there, count.here, count.less), (8, 8, less));
        assert_eq!(state(&site), (said.into(), 8, 8, false));
        assert_eq!(here(&site), before);
        assert_eq!(tree(&site), folders);
        let text = report(&site);
        // The run that made it says it.
        let role = text.contains("the folder \"Junk\" is here without its role \"junk\"");
        assert_eq!(role, less == 1, "{text}");
        assert!(text.contains("\nthe account has moved here: "), "{text}");
        for word in ["message \"", "deleted there", "Trash", "Unused"] {
            assert!(!text.contains(word), "{text}");
        }
        assert!(text.contains("the folder \"Note\" was deleted here"));
    }
    // The owner deletes one of the new ones, and it does not come back.
    let gone = json!({"destroy": [id_of(&site, "m7")]});
    set(&site, &site.password, gone);
    before.remove("m7");
    let count = copy_new(&site, &site.run, &fake).unwrap();
    assert_eq!((count.here, count.deleted), (7, 1));
    assert_eq!(here(&site), before);
    // An old server that is emptied then is nobody's loss.
    fake.borrow_mut().mail.clear();
    fake.borrow_mut().folders.truncate(3);
    copy_new(&site, &site.run, &fake).unwrap();
    assert_eq!(state(&site).0, "complete");
    assert_eq!(here(&site), before);
    assert_eq!(tree(&site), folders);
}

/// All that a person can do with a message here, against all that can happen
/// to it there: behind the switch, only the one side counts.
#[test]
fn behind_the_switch_no_change_there_reaches_what_is_here() {
    let site = Site::new();
    let fake = RefCell::new(full(6));
    fake.borrow_mut().folders.push(there("b", "B", None, None));
    open(&site);
    copy(&site, &fake).unwrap();
    for id in ["m003", "m004", "m005"] {
        change(&site, id, json!({"keywords/$flagged": true}));
    }
    let before = here(&site);
    for at in [0, 3] {
        let fake = &mut fake.borrow_mut().mail;
        fake[at].folders = vec!["b".into()];
        fake[at + 1].keywords = vec!["x".into()];
    }
    fake.borrow_mut()
        .mail
        .retain(|one| !["m002", "m005"].contains(&&*one.id));
    // Also where every second answer of the store is lost.
    let relay = Relay::with(&site.run, Role::Copy, |before| {
        (before % 2 == 1).then_some(Cut::After)
    });
    for run in [&relay.run(), &site.run] {
        for _ in 0..2 {
            let _ = copy_new(&site, run, &fake);
            assert_eq!(here(&site), before);
        }
    }
    // Going back makes the other server count again for what nobody changed.
    again(&site, &site.run, &fake, 0).unwrap();
    let now = here(&site);
    assert_eq!(now["m000"].0, ["B"]);
    assert_eq!(now["m001"].1, ["x"]);
    assert_eq!(now["m002"].0, ["Trash"]);
    for id in ["m003", "m004", "m005"] {
        assert_eq!(now[id], before[id], "{id}");
    }
}
