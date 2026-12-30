//! A copy that is made again takes over what changed on the other server
//! since, but for what was changed here.
use super::{
    changes::{ask, emails, folder, set},
    copying::{account, copy, copy_by, edit, folders, open, report, seen, state, Edit},
    meanwhile::folder_id,
    *,
};
use crate::copying::tests::{folder as there, mail, Fake, Mail};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicUsize, Ordering},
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
            let count = copy_by(&site, &relay.run(), &fake, 40).unwrap();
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
                (_, "nothing" | "gone")
                    | ("delete", _)
                    | ("same", "flag")
                    | ("nothing", "flag" | "move")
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
