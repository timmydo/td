//! What the person deletes does not come back, wherever it is stopped: a
//! table over every step between the asking and nothing left, each refused
//! by the disk, and the profile as each leaves it opened again (DESIGN.md
//! §6, "Forgetting in steps").

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use td_fs::TempDir;

use crate::cookies::{Context, Cookies, Shared};

use crate::origins::{file_name, key, Kept};
use crate::profile::{self, Forgetting, Profile};
use td_alloc::BudgetShared;
use td_url::Url;

/// Which steps the disk refuses, counted from one.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Refusal {
    None,
    One(usize),
    /// From this one on until the person has the answer, and for good.
    Answer(usize),
    Ever(usize),
}

impl Refusal {
    fn refuses(self, step: usize, answered: bool) -> bool {
        match self {
            Self::None => false,
            Self::One(one) => step == one,
            Self::Answer(from) => step >= from && !answered,
            Self::Ever(from) => step >= from,
        }
    }

    /// The steps before the first refused, which are as without it.
    fn alike(self) -> usize {
        match self {
            Self::None => 0,
            Self::One(first) | Self::Answer(first) | Self::Ever(first) => first.saturating_sub(1),
        }
    }
}

struct Trial {
    from: PathBuf,
    refusal: Refusal,
    /// The profile's directory as it was before each step, and which of
    /// them has the sites' directory as it was last synced.
    before: Vec<TempDir>,
    synced: Vec<usize>,
    answered: Option<usize>,
}

thread_local! {
    static TRIAL: RefCell<Option<Trial>> = const { RefCell::new(None) };
}

/// Before each write, rewrite and removal: whether the disk refuses it. Only
/// on a thread that has a trial under way.
pub(crate) fn step() -> bool {
    next(false)
}

/// The same before the sites' directory is synced.
pub(crate) fn sync_step() -> bool {
    next(true)
}

fn next(sync: bool) -> bool {
    TRIAL.with_borrow_mut(|trial| {
        let Some(trial) = trial else {
            return false;
        };
        let last = trial.before.len();
        trial.before.push(copy(&trial.from));
        let refused = trial.refusal.refuses(last + 1, trial.answered.is_some());
        if trial.synced.is_empty() {
            trial.synced.push(0);
        }
        let synced = trial.synced.last().copied().unwrap();
        trial
            .synced
            .push(if sync && !refused { last } else { synced });
        refused
    })
}

fn copy_file(from: &Path, to: &Path) {
    std::fs::copy(from, to).unwrap();
    let made = std::fs::metadata(from).unwrap().modified().unwrap();
    let file = std::fs::File::options().write(true).open(to).unwrap();
    file.set_modified(made).unwrap();
}

/// A power cut: the files removed since the sites' directory was last synced,
/// as in `synced`, are in `dir` again. Whether there was one.
fn cut(dir: &Path, synced: &Path) -> bool {
    let (sites, was) = (dir.join("sites"), synced.join("sites"));
    let mut any = false;
    for found in std::fs::read_dir(was).unwrap() {
        let found = found.unwrap();
        let to = sites.join(found.file_name());
        if !to.exists() {
            copy_file(&found.path(), &to);
            any = true;
        }
    }
    any
}

/// `from`, its files' times with them.
fn copy(from: &Path) -> TempDir {
    fn all(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for found in std::fs::read_dir(from).unwrap() {
            let found = found.unwrap();
            let (name, to) = (found.path(), to.join(found.file_name()));
            if found.file_type().unwrap().is_dir() {
                all(&name, &to);
            } else {
                copy_file(&name, &to);
            }
        }
    }
    let to = TempDir::new("td-web-forgotten").unwrap();
    all(from, to.path());
    to
}

const GONE: &str = "https://gone.test";
const KEPT: &str = "https://kept.test";
const OTHER: &str = "https://other.test";

struct Window {
    cookies: Shared,
    profile: BudgetShared<Profile>,
}

fn url(origin: &str) -> Url {
    Url::parse(origin).unwrap()
}

impl Window {
    fn open(dir: &Path) -> Self {
        let (file, aside) = (dir.join("profile.tdkv"), dir.join("aside"));
        let profile = profile::open_at(&file, &aside).unwrap().profile;
        let budget = td_alloc::Budget::new(4096).unwrap();
        let profile = BudgetShared::new(&budget, profile).unwrap();
        let cookies = Cookies::for_window(usize::MAX, usize::MAX).unwrap();
        cookies.restore(profile.try_clone().unwrap());
        Self { cookies, profile }
    }

    fn set(&self, origin: &str, line: &str) {
        let headers = [("set-cookie".into(), line.into())];
        self.cookies.keep(&url(origin), &headers);
    }

    fn store(&self, origin: &str, image: &[u8]) -> bool {
        let origins = self.profile.origins();
        origins.is_some_and(|origins| origins.held().write(origin, image) == Kept::Yes)
    }

    fn written(&self) {
        if let Some(origins) = self.profile.origins() {
            origins.finish();
        }
    }
}

/// What a later start finds.
#[derive(Clone, Copy, Debug)]
struct Found {
    cookie: bool,
    site: bool,
    new_cookie: bool,
    new_site: bool,
    kept_cookie: bool,
    kept_site: bool,
}

fn found(window: &Window) -> Found {
    let cookie = |origin: &str, value: &str| {
        let mut out = window.cookies.header_buffer().unwrap();
        window
            .cookies
            .header(&url(origin), Context::SameSite, &mut out);
        out.as_str().contains(value)
    };
    let budget = td_alloc::Budget::new(1 << 20).unwrap();
    let site = |origin: &str, value: &[u8]| {
        let mut out = td_alloc::BudgetVec::new(&budget).unwrap();
        let origins = window.profile.origins().unwrap();
        origins.held().read(origin, &mut out).unwrap();
        out.starts_with(value)
    };
    Found {
        cookie: cookie(GONE, "forgotten"),
        site: site(GONE, b"forgotten"),
        new_cookie: cookie(GONE, "new"),
        new_site: site(GONE, b"new"),
        kept_cookie: cookie(KEPT, "kept"),
        kept_site: site(KEPT, b"kept"),
    }
}

/// Whether any file under `dir` holds a byte of what was forgotten.
fn bytes(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().any(|found| {
        let path = found.unwrap().path();
        if path.is_dir() {
            return bytes(&path);
        }
        let held = std::fs::read(&path).unwrap();
        held.windows(9).any(|part| part == b"forgotten")
    })
}

/// An older td-web's run, which knows of the profile's own file alone.
fn older(dir: &Path, run: impl Fn(&mut td_kv::WriteTxn<'_>)) {
    let store = td_kv::Store::open(dir.join("profile.tdkv")).unwrap();
    let mut write = store.write();
    run(&mut write);
    write.commit().unwrap();
}

/// It forgets all, by clearing the tables it knows.
fn older_forgets(dir: &Path) {
    let store = td_kv::Store::open(dir.join("profile.tdkv")).unwrap();
    let read = store.read();
    let mut write = store.write();
    for name in ["cookies", "indexed"] {
        for (key, _) in read.table(name).into_iter().flat_map(|table| table.iter()) {
            write.remove(name, key);
        }
    }
    write.commit().unwrap();
    drop(read);
    store.compact().unwrap();
}

/// What was there when the person asked.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Before {
    /// Sites' files, one with a page's write not yet on the disk.
    Files,
    /// As `Files`, the one asked for written by a clock a day ahead.
    Ahead,
    /// A file, and rows an older td-web left that this start could not
    /// carry: the sites' store is not open.
    Rows,
    /// As `Files`, and the cookies' own store does not open in this run.
    Unopened,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Ask {
    All,
    Host,
    Origin,
}

fn prepare(dir: &Path, before: Before) {
    let window = Window::open(dir);
    window.set(GONE, "c=forgotten; Max-Age=600");
    window.set(KEPT, "c=kept; Max-Age=600");
    assert!(window.store(GONE, b"forgotten in a file"));
    if before != Before::Rows {
        assert!(window.store(KEPT, b"kept"));
    }
    drop(window);
    if before == Before::Ahead {
        let mut name = [0; 64];
        file_name(&key(GONE), &mut name);
        let file = dir.join("sites").join(std::str::from_utf8(&name).unwrap());
        let file = std::fs::File::options().write(true).open(file).unwrap();
        let day = std::time::Duration::from_secs(86_400);
        file.set_modified(std::time::SystemTime::now() + day)
            .unwrap();
    }
    if before == Before::Rows {
        older(dir, |write| {
            write.insert("indexed", GONE.as_bytes(), b"forgotten in a row");
            write.insert("indexed", KEPT.as_bytes(), b"kept");
        });
    }
}

/// The cookies' own store as one that does not open.
fn away(dir: &Path) {
    let own = dir.join("cookies.tdkv");
    std::fs::rename(&own, dir.join("cookies.away")).unwrap();
    std::fs::create_dir(&own).unwrap();
}

/// And as it opens again, with all it held.
fn back(dir: &Path) {
    let (own, away) = (dir.join("cookies.tdkv"), dir.join("cookies.away"));
    if away.exists() {
        std::fs::remove_dir(&own).unwrap();
        std::fs::rename(&away, &own).unwrap();
    }
}

struct Ran {
    answer: Forgetting,
    /// The profile's directory before each step and at the end, and the
    /// first that has the person answered.
    at: Vec<TempDir>,
    /// Of each, the one with the sites' directory as last synced.
    synced: Vec<usize>,
    answered: usize,
    /// The first that has the answer after it kept.
    kept: usize,
    steps: usize,
    /// The steps up to the last one refused were before the answer.
    healed: bool,
    /// The window said that the page's last write is not kept.
    told: bool,
}

/// `ask` from `before`, and then a page at the same site that goes on.
fn run(before: Before, ask: Ask, refusal: Refusal) -> Ran {
    let dir = TempDir::new("td-web-forgotten").unwrap();
    prepare(dir.path(), before);
    let begin = |refusal| {
        let trial = Trial {
            from: dir.path().to_path_buf(),
            refusal,
            before: Vec::new(),
            synced: Vec::new(),
            answered: None,
        };
        TRIAL.set(Some(trial));
    };
    if before == Before::Rows {
        begin(Refusal::Ever(1));
    }
    if before == Before::Unopened {
        away(dir.path());
    }
    let window = Window::open(dir.path());
    TRIAL.set(None);
    assert_eq!(window.profile.origins().is_none(), before == Before::Rows);
    if before != Before::Rows {
        assert!(window.store(GONE, b"forgotten on its way"));
    }
    begin(refusal);
    let answer = match ask {
        Ask::All => window.cookies.forget().profile,
        Ask::Host => window.cookies.forget_host("gone.test"),
        Ask::Origin => {
            let mut held = window.profile.origins().map(|origins| origins.held());
            window.profile.forget_origin(held.as_mut(), GONE)
        }
    };
    let answered = TRIAL.with_borrow_mut(|trial| {
        let trial = trial.as_mut().unwrap();
        trial.answered = Some(trial.before.len());
        trial.before.len()
    });
    // A script sets the same cookie again; before its task ends, another
    // site's answer is kept.
    window.cookies.script_sets(&url(GONE), "c=new; Max-Age=600");
    window.set(OTHER, "o=1; Max-Age=600");
    let kept = TRIAL.with_borrow(|trial| trial.as_ref().map_or(0, |trial| trial.before.len()));
    window.cookies.script_ends(&url(GONE));
    window.store(GONE, b"new");
    window.written();
    let told = window
        .profile
        .origins()
        .is_some_and(|origins| origins.noticed().is_some());
    let trial = TRIAL.take().unwrap();
    let steps = trial.before.len();
    drop(window);
    let mut at = trial.before;
    at.push(copy(dir.path()));
    let healed = match refusal {
        Refusal::None | Refusal::Answer(_) => true,
        Refusal::One(one) => one <= answered,
        Refusal::Ever(_) => false,
    };
    Ran {
        answer,
        at,
        synced: trial.synced,
        answered,
        kept,
        steps,
        healed,
        told,
    }
}

/// Holds every directory of `ran` to what the person was told.
fn judge(before: Before, ask: Ask, refusal: Refusal) -> Ran {
    let ran = run(before, ask, refusal);
    for power_cut in [false, true] {
        hold(&ran, before, ask, refusal, power_cut);
    }
    ran
}

fn hold(ran: &Ran, before: Before, ask: Ask, refusal: Refusal, power_cut: bool) {
    let refused = ran.answer == Forgetting::Refused;
    let mut last: Option<Found> = None;
    for (at, dir) in ran.at.iter().enumerate().skip(refusal.alike()) {
        let said = format!(
            "{before:?} {ask:?} {refusal:?} {power_cut}, before step {} of {}, answered {:?} at {}",
            at + 1,
            ran.steps,
            ran.answer,
            ran.answered
        );
        let dir = copy(dir.path());
        if power_cut && !cut(dir.path(), ran.at[ran.synced[at]].path()) {
            continue;
        }
        back(dir.path());
        let window = Window::open(dir.path());
        let now = found(&window);
        drop(window);
        // What is asked for goes at once, or not at all.
        let (cookie, site) = (ask != Ask::Origin, ask != Ask::Host);
        let some = cookie && now.cookie || site && now.site;
        let every = (!cookie || now.cookie) && (!site || now.site);
        if !refused {
            assert!(!some || every, "half: {now:?}, {said}");
            assert!(!some || at < ran.answered, "still there: {now:?}, {said}");
        }
        // A forgetting refused is made good by the next answer kept.
        if ran.healed && ask == Ask::All && at >= ran.kept {
            assert!(!some, "kept on: {now:?}, {said}");
        }
        // Nothing gone at one step is there after another.
        if let Some(last) = last {
            assert!(last.cookie || !now.cookie, "the cookie is back, {said}");
            assert!(last.site || !now.site, "the site is back, {said}");
        }
        last = Some(now);
        // No other is touched.
        assert!(
            ask == Ask::Origin || now.site || ask == Ask::All || at >= ran.answered,
            "{said}"
        );
        assert!(
            ask != Ask::Origin || now.cookie || at >= ran.answered,
            "{said}"
        );
        let all = ask == Ask::All;
        // A store that did not open is emptied of every host, as is said.
        let emptied = before == Before::Unopened && ran.answer == Forgetting::Later;
        let cookie = now.kept_cookie || ask == Ask::Host && emptied;
        assert!(all || cookie && now.kept_site, "{now:?}, {said}");
        if at < ran.steps || !ran.healed {
            continue;
        }
        // The disk is well again and the window closed.
        assert!(now.new_cookie, "{now:?}, {said}");
        // A mark that stays may reach past the clock: then no file is made
        // before it, and the window says that the disk refuses.
        let unkept = before == Before::Rows || ran.told;
        assert!(now.new_site || unkept, "{now:?}, {said}");
        if all {
            assert!(!some, "after all: {now:?}, {said}");
            assert!(!bytes(dir.path()), "its bytes, {said}");
        }
    }
}

fn every_step(before: Before) {
    for ask in [Ask::All, Ask::Host, Ask::Origin] {
        let whole = judge(before, ask, Refusal::None);
        assert_ne!(whole.answer, Forgetting::Refused);
        for refusal in [Refusal::One, Refusal::Answer, Refusal::Ever] {
            let mut step = 1;
            loop {
                let ran = judge(before, ask, refusal(step));
                let last = match refusal(step) {
                    Refusal::Answer(_) => ran.answered,
                    _ => ran.steps,
                };
                step += 1;
                if step > last {
                    break;
                }
            }
        }
    }
}

#[test]
fn what_the_person_deletes_does_not_come_back() {
    every_step(Before::Files);
}

#[test]
fn nor_a_file_dated_ahead_of_the_clock() {
    every_step(Before::Ahead);
}

#[test]
fn nor_where_the_sites_store_is_not_open() {
    every_step(Before::Rows);
}

#[test]
fn nor_where_the_cookies_store_is_not_open() {
    every_step(Before::Unopened);
}

/// An older td-web runs in between, after a rollback: what it keeps is
/// taken in, and nothing of the forgotten with it.
#[test]
fn nor_with_an_older_td_web_in_between() {
    for before in [Before::Files, Before::Ahead, Before::Rows, Before::Unopened] {
        for ask in [Ask::All, Ask::Host, Ask::Origin] {
            let ran = run(before, ask, Refusal::None);
            for (at, dir) in ran.at.iter().enumerate().skip(ran.answered) {
                older(dir.path(), |write| {
                    write.insert("indexed", OTHER.as_bytes(), b"of the older");
                });
                back(dir.path());
                let window = Window::open(dir.path());
                let now = found(&window);
                assert!(ask == Ask::Origin || !now.cookie, "{before:?} {ask:?} {at}");
                assert!(ask == Ask::Host || !now.site, "{before:?} {ask:?} {at}");
                let mut out =
                    td_alloc::BudgetVec::new(&td_alloc::Budget::new(4096).unwrap()).unwrap();
                let origins = window.profile.origins().unwrap();
                origins.held().read(OTHER, &mut out).unwrap();
                assert_eq!(&*out, b"of the older", "{before:?} {ask:?} {at}");
            }
        }
    }
}

/// The older td-web is the one that forgets. The start after it is stopped
/// or refused at each step, the person clears another host's cookies in
/// that run, and only a later start has a willing disk.
#[test]
fn nor_what_an_older_td_web_forgot() {
    for refusal in [Refusal::One, Refusal::Answer, Refusal::Ever] {
        let mut step = 1;
        loop {
            let dir = TempDir::new("td-web-forgotten").unwrap();
            prepare(dir.path(), Before::Files);
            older_forgets(dir.path());
            TRIAL.set(Some(Trial {
                from: dir.path().to_path_buf(),
                refusal: refusal(step),
                before: Vec::new(),
                synced: Vec::new(),
                answered: None,
            }));
            let window = Window::open(dir.path());
            TRIAL.with_borrow_mut(|trial| {
                let trial = trial.as_mut().unwrap();
                trial.answered = Some(trial.before.len());
            });
            window.cookies.forget_host("other.test");
            window.set(OTHER, "o=1; Max-Age=600");
            drop(window);
            let trial = TRIAL.take().unwrap();
            let steps = trial.before.len();
            for (at, dir) in trial.before.iter().chain([&dir]).enumerate() {
                let window = Window::open(dir.path());
                let now = found(&window);
                assert!(
                    !now.cookie && !now.site,
                    "{:?}, {at} of {steps}",
                    refusal(step)
                );
                drop(window);
                assert!(!bytes(dir.path()), "{:?}, {at} of {steps}", refusal(step));
            }
            step += 1;
            if step > steps {
                break;
            }
        }
    }
}
