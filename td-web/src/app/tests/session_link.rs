//! Links to a terminal session, handed to a stand-in for the desktop.
use super::*;
use crate::session_link::{Answer, Opener};
use std::sync::Mutex;

/// A desktop that keeps what it was asked and answers when told to.
struct Desk {
    asked: Mutex<Vec<String>>,
    answers: Mutex<Receiver<Answer>>,
}

impl Opener for Desk {
    fn open(&self, link: &str) -> Answer {
        self.asked.lock().unwrap().push(link.to_string());
        // A test that ends without an answer leaves no thread to panic.
        let answer = self.answers.lock().unwrap().recv();
        answer.unwrap_or(Answer::Cancelled)
    }
}

fn desk() -> (&'static Desk, mpsc::Sender<Answer>) {
    let (send, answers) = mpsc::channel();
    let desk = Box::leak(Box::new(Desk {
        asked: Mutex::new(Vec::new()),
        answers: Mutex::new(answers),
    }));
    (desk, send)
}

fn answered(app: &mut App) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.session.is_some() && Instant::now() < deadline {
        app.poll(0);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(app.session.is_none());
}

fn page(markup: &str) -> App {
    let table = Table::default().page("https://example.org/p", "text/html", markup);
    let mut app = app_over(Arc::new(table));
    typed(&mut app, "example.org/p");
    settle(&mut app);
    app
}

const ASKING: &str = "the desktop asks whether to open the session";
const ASKED: &str = "the desktop asks about a session already";
const DRIVEN: &str =
    "not asked: a session's link is the person's to follow, not the control seam's";

/// A link is asked about however it is followed, the page staying as it
/// is, and one at a time.
#[test]
fn a_followed_session_link_is_handed_to_the_desktop() {
    let mut app = page(
        "<a href=' td-mux://tdbox2/codex\n'>one</a> \
         <a target=_blank href='td-mux://tdbox2'>two</a>",
    );
    let (desk, answers) = desk();
    app.opener = desk;
    for (link, behind, answer, said) in [
        (0, false, Answer::Opened, ""),
        (0, true, Answer::Cancelled, ""),
        (1, false, Answer::Refused("why"), "why"),
    ] {
        app.follow_link(link, behind);
        assert_eq!(app.status_text(), ASKING);
        app.follow_link(link, behind);
        assert_eq!(app.status_text(), ASKED);
        answers.send(answer).unwrap();
        answered(&mut app);
        if !said.is_empty() {
            assert_eq!(app.status_text(), said);
        }
        assert!(![ASKING, ASKED].contains(&&*app.status_text()));
        assert!(app.loading.is_none());
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(
            app.current.visible_url().unwrap().text(),
            "https://example.org/p"
        );
    }
    let asked = desk.asked.lock().unwrap();
    let first = "td-mux://tdbox2/codex";
    assert_eq!(*asked, [first, first, "td-mux://tdbox2"]);
}

#[test]
fn a_typed_session_address_is_handed_to_the_desktop() {
    let (desk, answers) = desk();
    let mut app = page("<p>here</p>");
    app.opener = desk;
    key(&mut app, "C-l");
    type_address(&mut app, "td-mux://tdbox2/codex");
    assert_eq!(app.status_text(), ASKING);
    // Handed over: the row names the page again, and keys are the page's.
    assert!(app.focus == Focus::Page);
    assert_eq!(app.address.text(), "https://example.org/p");
    answers.send(Answer::Opened).unwrap();
    answered(&mut app);
    key(&mut app, "C-l");
    type_address(&mut app, "td-mux://tdbox2/a b");
    assert!(app.focus == Focus::Address, "a name to put right stays");
    key(&mut app, "C-l");
    type_address(&mut app, "td-mux://tdbox2");
    answers.send(Answer::Opened).unwrap();
    answered(&mut app);
    assert_eq!(
        *desk.asked.lock().unwrap(),
        ["td-mux://tdbox2/codex", "td-mux://tdbox2"]
    );
}

/// Nothing outside the grammar leaves td-web, and no script, refresh or
/// form asks for the person.
#[test]
fn only_the_person_s_own_well_formed_link_is_handed_over() {
    let (desk, _answers) = desk();
    let mut app = page(
        "<meta http-equiv=refresh content='1;url=td-mux://tdbox2/codex'>\
         <a href='td-mux://tdbox2/a b'>one</a> <a href='td-mux:tdbox2'>two</a>\
         <form action='td-mux://tdbox2/codex'><button>go</button></form>",
    );
    app.opener = desk;
    app.follow_link(0, false);
    assert!(
        app.status_text().starts_with("not a session's address"),
        "{}",
        app.status_text()
    );
    app.follow_link(1, false);
    assert_eq!(app.status_text(), "td-web does not open td-mux addresses");
    app.follow(
        td_url::address("td-mux://tdbox2/codex").unwrap(),
        crate::app::Chooser::Page,
    );
    assert_eq!(app.status_text(), "td-web does not open td-mux addresses");
    app.go_by("td-mux://tdbox2/codex", crate::app::Chooser::Elsewhere);
    assert_eq!(app.status_text(), "td-web does not open td-mux addresses");
    assert!(app.session.is_none());
    assert!(desk.asked.lock().unwrap().is_empty());
}

/// A command line and the control seam can be another program's, so neither
/// raises the question: `td-web LINK`, `open`, a typed address and a
/// followed link.
#[test]
fn no_other_program_has_the_person_asked() {
    let (desk, _answers) = desk();
    let mut app = page("<a href='td-mux://tdbox2/codex'>one</a>");
    app.opener = desk;
    app.launch(Some("td-mux://tdbox2/codex"));
    assert_eq!(app.status_text(), "td-web does not open td-mux addresses");
    app.open("td-mux://tdbox2/codex");
    assert_eq!(app.status_text(), DRIVEN);
    app.driven = true;
    key(&mut app, "C-l");
    type_address(&mut app, "td-mux://tdbox2/codex");
    assert_eq!(app.status_text(), DRIVEN);
    app.message = None;
    app.follow_link(0, false);
    assert_eq!(app.status_text(), DRIVEN);
    assert!(app.session.is_none());
    assert!(desk.asked.lock().unwrap().is_empty());
}

/// A click waits for the page's scripts, and stays the seam's or the
/// person's until then.
#[test]
fn a_click_a_script_held_back_is_still_whose_it_was() {
    for driven in [true, false] {
        let (desk, _answers) = desk();
        let table = Table::default().page(
            "https://example.org/p",
            "text/html",
            "<a href='td-mux://tdbox2/codex'>one</a>\
             <script>document.addEventListener('click',()=>{})</script>",
        );
        let mut app = app_over(Arc::new(table));
        app.script = true;
        typed(&mut app, "example.org/p");
        settle(&mut app);
        wait(&mut app, |app| app.current.task.is_none());
        relaid(&mut app);
        app.opener = desk;
        app.driven = driven;
        let at = point(&app, 0, 1);
        app.click_at(at, 5000);
        app.driven = false;
        assert!(app.current.task.is_some());
        wait(&mut app, |app| app.current.task.is_none());
        assert_eq!(app.status_text(), if driven { DRIVEN } else { ASKING });
        assert_eq!(app.session.is_some(), !driven);
    }
}

/// A bus that never accepts holds the one thread, however often a link is
/// followed, and the status row says so. A late answer says nothing more,
/// and then the next link is asked about.
#[test]
fn a_stuck_link_holds_the_one_thread_and_says_so() {
    let mut app = page("<a href='td-mux://tdbox2/codex'>one</a>");
    let (desk, answers) = desk();
    app.opener = desk;
    app.follow_link(0, false);
    app.poll(0);
    assert_eq!(app.status_text(), ASKING);
    app.session.as_mut().unwrap().patience = Some(Instant::now());
    app.poll(0);
    let stalled =
        "a session's link still waits: the desktop's session bus does not answer; try again later";
    assert_eq!(app.status_text(), stalled);
    for _ in 0..3 {
        app.message = None;
        app.follow_link(0, false);
        assert_eq!(app.status_text(), stalled);
        app.poll(0);
    }
    assert!(app.session.is_some());
    app.message = None;
    answers.send(Answer::Refused("late")).unwrap();
    answered(&mut app);
    assert_ne!(app.status_text(), "late");
    assert_eq!(desk.asked.lock().unwrap().len(), 1);
    app.follow_link(0, false);
    assert_eq!(app.status_text(), ASKING);
    answers.send(Answer::Opened).unwrap();
    answered(&mut app);
    assert_eq!(desk.asked.lock().unwrap().len(), 2);
}
