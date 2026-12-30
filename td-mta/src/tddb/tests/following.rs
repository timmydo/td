//! A copy that is made again takes over what changed on the other server
//! since, but for what was changed here.
use super::{
    changes::{ask, emails, folder, set},
    copying::{account, copy, copy_by, open, report, seen, state},
    *,
};
use crate::copying::tests::{folder as there, mail, Fake, Mail};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicUsize, Ordering},
};

/// The names of a message's folders and its flags, both in order.
type Places = (Vec<String>, Vec<String>);

fn subject(bytes: &str) -> String {
    let line = bytes
        .lines()
        .find_map(|line| line.strip_prefix("Subject: "));
    line.unwrap().to_owned()
}

/// Each message here by its subject. The numbers that the store keeps of
/// each folder are what they say.
fn here(site: &Site) -> BTreeMap<String, Places> {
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
fn those(fake: &Fake) -> BTreeMap<String, Places> {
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
fn id_of(site: &Site, subject: &str) -> String {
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
    assert!(done["notUpdated"].is_null(), "{done:?}");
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
