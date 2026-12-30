//! Whoever uses an account while it is copied does each thing that can be
//! done to a folder or a message once between any two steps of the run. None
//! of that ends the run, what was done last here holds, and whatever is not
//! in its place then is named and is there after the next run.
use super::{
    changes::{ask, folder, set},
    copying::{
        as_it_is, copy, copy_calmly, copy_so, copy_through, edit, open, report, state, Edit,
    },
    following::{delete, here, id_of, those, trashed, tree, Places},
    *,
};
use crate::copying::tests::{folder as there, mail, Fake, Mail};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Mutex,
    },
};

/// How many cases are tried at once.
const TOGETHER: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Act {
    /// The folder is deleted, if it is empty.
    Delete(&'static str),
    /// All messages in the first go to the owner's folder, and it is deleted.
    Empty(&'static str),
    Rename(&'static str),
    /// The first goes into the second, or to the top.
    Move(&'static str, Option<&'static str>),
    Make(&'static str),
    Order(&'static str),
    /// Of messages.
    Flag(&'static str),
    Take(&'static str),
    Destroy(&'static str),
    /// Other mail comes.
    Arrive,
    /// The clock is wrong for a while, and the same run starts from its
    /// beginning.
    Clock,
}

const ACTS: &[Act] = &[
    Act::Delete("To"),
    Act::Delete("Box"),
    Act::Delete("Late"),
    Act::Delete("Lower"),
    Act::Empty("Old"),
    Act::Empty("Work"),
    Act::Empty("To"),
    Act::Rename("To"),
    Act::Rename("Work"),
    Act::Move("To", Some("Box")),
    Act::Move("Box", Some("Work")),
    Act::Move("Deep", None),
    Act::Order("To"),
    Act::Make("Late"),
    Act::Make("Outer"),
    Act::Flag("m1"),
    Act::Flag("m2"),
    Act::Take("m1"),
    Act::Take("m3"),
    Act::Take("n1"),
    // It went into a folder there that was deleted here.
    Act::Flag("m5"),
    Act::Take("m5"),
    Act::Destroy("m5"),
    Act::Destroy("m1"),
    Act::Destroy("n3"),
    Act::Delete("Trash"),
    Act::Rename("Trash"),
    Act::Empty("Trash"),
    // These two were deleted there.
    Act::Flag("m6"),
    Act::Take("m6"),
    Act::Destroy("m6"),
    Act::Destroy("m7"),
    Act::Arrive,
    Act::Clock,
];

/// What the owner did, if it could be done.
#[derive(Default)]
struct Did {
    /// The folder that was changed, and how it was then.
    folder: Option<Json>,
    /// The folder that was deleted, and its name.
    gone: Option<(String, &'static str)>,
    /// The messages that were changed, and how they were then.
    mail: BTreeMap<String, Option<Places>>,
}

pub(super) fn folder_id(site: &Site, name: &str) -> Option<String> {
    let every = json!({"ids": null});
    let every = ask(site.service(), &site.password, "Mailbox/get", every);
    let mut every = every["list"].as_array().unwrap().iter();
    let one = every.find(|one| one["name"] == json!(name))?;
    Some(one["id"].as_str().unwrap().to_owned())
}

/// Each message here, but for the other mail.
fn copied(site: &Site) -> BTreeMap<String, Places> {
    let mut all = here(site);
    all.retain(|id, _| id.len() == 2);
    all
}

impl Act {
    fn go(self, site: &Site) -> Did {
        let mut did = Did::default();
        let ask = |args| ask(site.service(), &site.password, "Mailbox/set", args);
        let set = |args| set(site, &site.password, args);
        let destroy = |did: &mut Did, id: String, name| {
            let done = ask(json!({"destroy": [id.as_str()]}));
            did.gone = done["notDestroyed"].is_null().then_some((id, name));
        };
        let update = |did: &mut Did, id: String, change: Edit<'_>| {
            if edit(site, &id, &change) {
                did.folder = Some(as_it_is(site, &id));
            }
        };
        let mine = || json!({folder_id(site, "Mine").unwrap().as_str(): true});
        match self {
            Self::Delete(name) => {
                if let Some(id) = folder_id(site, name) {
                    destroy(&mut did, id, name);
                }
            }
            Self::Empty(name) => {
                let Some(id) = folder_id(site, name) else {
                    return did;
                };
                for (subject, (folders, _)) in copied(site) {
                    if folders.iter().any(|one| one == name) {
                        let one = id_of(site, &subject);
                        let done = set(json!({"update": {one.as_str(): {"mailboxIds": mine()}}}));
                        assert!(done["notUpdated"].is_null(), "{done:?}");
                        let now = copied(site).remove(&subject);
                        did.mail.insert(subject, now);
                    }
                }
                destroy(&mut did, id, name);
            }
            Self::Rename(name) => {
                if let Some(id) = folder_id(site, name) {
                    update(&mut did, id, Edit::Name("Named"));
                }
            }
            Self::Order(name) => {
                if let Some(id) = folder_id(site, name) {
                    update(&mut did, id, Edit::Order(7));
                }
            }
            Self::Move(name, outer) => {
                if let Some(id) = folder_id(site, name) {
                    let outer = outer.and_then(|outer| folder_id(site, outer));
                    update(&mut did, id, Edit::Outer(outer.as_deref()));
                }
            }
            Self::Make(name) => {
                let made = ask(json!({"create": {"new": {"name": name}}}));
                if let Some(id) = made["created"]["new"]["id"].as_str() {
                    did.folder = Some(as_it_is(site, id));
                }
            }
            Self::Flag(subject) | Self::Take(subject) | Self::Destroy(subject) => {
                if !copied(site).contains_key(subject) {
                    return did;
                }
                let id = id_of(site, subject);
                let done = match self {
                    Self::Flag(_) => json!({"update": {id.as_str(): {"keywords/$seen": null}}}),
                    Self::Take(_) => json!({"update": {id.as_str(): {"mailboxIds": mine()}}}),
                    _ => json!({"destroy": [id.as_str()]}),
                };
                let done = set(done);
                assert!(done["notUpdated"].is_null() && done["notDestroyed"].is_null());
                did.mail
                    .insert(subject.into(), copied(site).remove(subject));
            }
            Self::Arrive => {
                deliver(site.service(), &["alice@example.test"], MESSAGE);
            }
            Self::Clock => {}
        }
        did
    }
}

/// An account that was copied, with much that changed there since.
fn scene() -> (Site, RefCell<Fake>) {
    let site = Site::new();
    let mut fake = Fake::default();
    for (id, name, outer) in [
        ("to", "To", None),
        ("box", "Box", None),
        ("old", "Old", None),
        ("work", "Work", None),
        ("deep", "Deep", Some("work")),
        ("outer", "Outer", None),
    ] {
        fake.folders.push(there(id, name, outer, None));
    }
    let one = |id: &str, folder: &str, received| Mail {
        folders: vec![folder.into()],
        ..mail(id, received)
    };
    fake.mail = vec![
        one("m1", "in", 1_000),
        one("m2", "work", 1_001),
        one("m3", "old", 1_002),
        one("m4", "deep", 1_003),
        one("m5", "work", 1_004),
        one("m6", "work", 1_005),
        one("m7", "old", 1_006),
    ];
    fake.folders
        .push(there("trash", "Trash", None, Some("trash")));
    let fake = RefCell::new(fake);
    open(&site);
    assert_eq!(copy(&site, &fake).unwrap().less, 0);
    folder(&site, "Mine");
    delete(&site, "Outer");
    {
        let fake = &mut *fake.borrow_mut();
        // The last two were deleted there.
        fake.mail.truncate(5);
        fake.mail[0].folders = vec!["to".into()];
        fake.mail[1].keywords = vec!["$flagged".into()];
        fake.mail[2].folders = vec!["late".into()];
        fake.mail[4].folders = vec!["outer".into()];
        fake.folders.push(there("late", "Late", None, None));
        fake.folders
            .push(there("lower", "Lower", Some("outer"), None));
        for (id, folder) in [
            ("n1", "to"),
            ("n2", "box"),
            ("n3", "lower"),
            ("n4", "outer"),
        ] {
            fake.mail.push(one(id, folder, 2_000));
        }
        // It is changed on both sides for some of what is done.
        let work = fake
            .folders
            .iter_mut()
            .find(|one| one["id"] == json!("work"));
        *work.unwrap() = there("work", "Labour", None, None);
    }
    open(&site);
    (site, fake)
}

/// Whether a message that belongs into `wished` there is in its place.
fn is_right(places: &Places, wished: &Places, act: Act, did: &Did) -> bool {
    let is = |here: &String, there: &String| {
        // A folder that was changed here meanwhile keeps its name, and one
        // whose name was taken has a number.
        let own = did.folder.as_ref().and_then(|one| one["name"].as_str());
        match act {
            Act::Rename(name) if name == there || (name == "Work" && there == "Labour") => {
                here == there || Some(&**here) == own
            }
            Act::Order(name) | Act::Move(name, _) if name == "Work" => here == there,
            Act::Make(name) if name == there && own.is_some() => {
                here != there && here.starts_with(name)
            }
            _ => here == there,
        }
    };
    let (folders, flags) = places;
    let same = folders.len() == wished.0.len();
    same && folders.iter().zip(&wished.0).all(|(a, b)| is(a, b)) && *flags == wished.1
}

/// Do `act` before the step `at` of the run, or never if there are not so
/// many. Says how many there were.
fn try_one(act: Act, at: usize, only_new: bool) -> usize {
    let (site, fake) = scene();
    let site = Arc::new(site);
    let before = copied(&site);
    let (steps, did) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(None)));
    let bad = Arc::new(AtomicBool::new(false));
    let relay = {
        let run = site.run.clone();
        let (site, steps, did) = (site.clone(), steps.clone(), did.clone());
        let bad = bad.clone();
        let act = move |step| {
            steps.store(step + 1, Ordering::SeqCst);
            if step == at {
                *did.lock().unwrap() = Some(act.go(&site));
                bad.store(act == Act::Clock, Ordering::SeqCst);
            }
        };
        Relay::between(&run, Role::Copy, |_| None, act)
    };
    let what = format!("{act:?} before step {at}, only new: {only_new}");
    let sum = Cell::new(0);
    let mends = || sum.set(trashed(&site));
    let done = copy_through(&site, &relay.run(), &fake, only_new, &bad, &mends);
    relay.rest();
    assert!(done.is_ok(), "{what}: {done:?}");
    let steps = steps.load(Ordering::SeqCst);
    let did = did.lock().unwrap().take().unwrap_or_default();
    let mut wished = those(&fake.borrow());
    let is_away =
        |name: &String| *name == "Outer" || did.gone.as_ref().is_some_and(|(_, gone)| name == gone);
    for (id, (folders, _)) in wished.iter_mut() {
        // No folder that was deleted here is made again. What was here stays
        // where it was, and what is new goes to the inbox.
        if folders.iter().any(is_away) {
            let at = match &**id {
                "m1" => "Inbox",
                "m3" => "Old",
                "m5" => "Labour",
                _ => "Inbox",
            };
            *folders = vec![at.into()];
        }
    }
    for id in ["m6", "m7"] {
        wished.insert(id.into(), (vec!["Trash".into()], vec!["$seen".into()]));
    }
    if only_new {
        // The others stay as they were.
        wished.extend(before);
    }
    let holds = |text: &str| {
        let is_here = |id: &str| tree_ids(&site).iter().any(|one| one == id);
        if let Some((id, _)) = &did.gone {
            assert!(!is_here(id), "{what}: {text}");
        }
        if let Some(one) = &did.folder {
            assert_eq!(
                as_it_is(&site, one["id"].as_str().unwrap()),
                *one,
                "{what}: {text}"
            );
        }
        let now = copied(&site);
        for (id, places) in &did.mail {
            // The folder itself gets the name that it has there.
            let named = |places: &Places| {
                let mut places = places.clone();
                for name in places.0.iter_mut().filter(|name| *name == "Work") {
                    *name = "Labour".into();
                }
                places
            };
            let now = now.get(id).map(named);
            assert_eq!(now, places.as_ref().map(named), "{what} {id}: {text}");
        }
        now
    };
    let text = report(&site);
    assert_ne!(state(&site).0, "failed", "{what}");
    let now = holds(&text);
    // Each that went to the Trash is counted, and stays so.
    let went = ["m6", "m7"].iter().filter(|id| {
        let is_there = now.get(**id).is_some_and(|one| one.0 == ["Trash"]);
        is_there && !did.mail.contains_key(**id)
    });
    let kept = trashed(&site);
    assert!(kept >= went.count() as u64, "{what}: {kept}");
    assert!(kept >= sum.get(), "{what}: {kept} {sum:?}");
    for (id, wished) in &wished {
        let is_right = now
            .get(id)
            .is_some_and(|now| is_right(now, wished, act, &did));
        let is_named = text.contains(&format!("message {id:?}"));
        assert!(
            is_right || is_named || did.mail.contains_key(id),
            "{what} {id} {:?}: {text}",
            now.get(id)
        );
    }
    // The next run settles what is left, and the one behind it finds nothing.
    for _ in 0..2 {
        open(&site);
        copy_so(&site, &site.run, &fake, only_new).unwrap();
        let text = report(&site);
        let now = holds(&text);
        for (id, wished) in &wished {
            if !did.mail.contains_key(id) {
                let now = &now[id];
                assert!(
                    is_right(now, wished, act, &did),
                    "{what} {id} {now:?}: {text}"
                );
            }
        }
        // None is there twice, and none stands where it does not belong.
        let folders = tree(&site);
        for name in ["Late", "Lower", "Outer", "To", "Box", "Old"] {
            let like = |one: &(String, Option<String>)| one.0.starts_with(name);
            let own = usize::from(act == Act::Make(name) && did.folder.is_some());
            let count = usize::from(!is_away(&name.to_owned())) + own;
            let is_named = |one: &(String, _)| act == Act::Rename(name) && one.0 == "Named";
            let found = folders.iter().filter(|one| like(one) || is_named(one));
            assert_eq!(found.count(), count, "{what} {name}: {folders:?}");
            let line = format!("the folder {name:?} was deleted here, and is not made again: ");
            assert_eq!(text.contains(&line), is_away(&name.to_owned()), "{text}");
        }
        let lower = folders.iter().find(|one| one.0 == "Lower");
        assert!(lower.is_none_or(|one| one.1.is_none()), "{folders:?}");
    }
    steps
}

fn tree_ids(site: &Site) -> Vec<String> {
    let every = json!({"ids": null});
    let every = ask(site.service(), &site.password, "Mailbox/get", every);
    let every = every["list"].as_array().unwrap().iter();
    every
        .map(|one| one["id"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn nothing_that_is_done_during_a_run_ends_it_or_is_undone() {
    try_all(9);
}

/// The same before every step. It is to be run by hand after a change of what
/// a copy does.
#[test]
#[ignore = "takes minutes"]
fn nothing_that_is_done_at_any_step_of_a_run_ends_it_or_is_undone() {
    try_all(1);
}

/// Each before one of so many steps, and each one before others.
fn try_all(every: usize) {
    for only_new in [false, true] {
        try_so(every, only_new);
    }
}

fn try_so(every: usize, only_new: bool) {
    let most = try_one(Act::Arrive, usize::MAX, only_new);
    assert!(most > 10, "{most}");
    println!("{most} steps");
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..TOGETHER {
            scope.spawn(|| loop {
                let case = next.fetch_add(1, Ordering::SeqCst);
                let (number, step) = (case / most, case % most);
                let Some(act) = ACTS.get(number) else {
                    return;
                };
                if (number + step) % every == 0 {
                    try_one(*act, step, only_new);
                }
            });
        }
    });
}

/// A run that did not wait for an answer asks again on another connection.
#[test]
fn a_step_waits_for_what_is_done_before_the_one_ahead_of_it() {
    let site = Site::new();
    let (begun, is_begun) = std::sync::mpsc::channel();
    let done = Arc::new(AtomicBool::new(false));
    let relay = {
        let done = done.clone();
        let act = move |step| {
            if step == 0 {
                begun.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(200));
                done.store(true, Ordering::SeqCst);
            }
        };
        Relay::between(&site.run, Role::Copy, |_| None, act)
    };
    let begin = || {
        let mut db = connect(&site.mail, &relay.run(), Role::Copy, &site.budget);
        db.begin(5000).unwrap();
        done.load(Ordering::SeqCst)
    };
    std::thread::scope(|scope| {
        let ahead = scope.spawn(begin);
        is_begun.recv().unwrap();
        assert!(begin());
        assert!(ahead.join().unwrap());
    });
}

/// It is half done then, which nobody else did.
#[test]
fn a_folder_is_deleted_while_a_message_goes_into_more_than_one_change_takes() {
    let site = Site::new();
    let mut fake = Fake::default();
    let many: Vec<_> = (0..230).map(|n| format!("f{n:03}")).collect();
    let folders = many.iter().map(|id| there(id, id, None, None));
    fake.folders.extend(folders);
    fake.mail = vec![Mail {
        folders: vec!["f000".into()],
        ..mail("m1", 1_000)
    }];
    let fake = RefCell::new(fake);
    open(&site);
    copy(&site, &fake).unwrap();
    fake.borrow_mut().mail[0].folders = many.clone();
    open(&site);
    let site = Arc::new(site);
    let gone = Arc::new(Mutex::new(None));
    let relay = {
        let (site, gone, run) = (site.clone(), gone.clone(), site.run.clone());
        let act = move |_| {
            let mut gone = gone.lock().unwrap();
            let is_in = &here(&site)["m1"].0;
            if gone.is_none() && is_in.len() > 1 {
                let left = many.iter().find(|name| !is_in.contains(name)).unwrap();
                delete(&site, left);
                *gone = Some(left.clone());
            }
        };
        Relay::between(&run, Role::Copy, |_| None, act)
    };
    let count = copy_calmly(&site, &relay.run(), &fake, 0).unwrap();
    relay.rest();
    let text = report(&site);
    assert!(gone.lock().unwrap().is_some(), "{text}");
    assert_eq!((count.here, count.less), (1, 0), "{text}");
    assert!(!text.contains("was changed here"), "{text}");
    assert_eq!(here(&site)["m1"].0.len(), 229, "{text}");
}
