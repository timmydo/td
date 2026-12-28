//! Handing a link to a terminal session to the desktop (`session_link.rs`).

use super::*;
use crate::session_link::{self, Answer};

/// What the status row says while the desktop asks the person.
const ASKING: &str = "the desktop asks whether to open the session";
const ASKED: &str = "the desktop asks about a session already";
const STALLED: &str =
    "a session's link still waits: the desktop's session bus does not answer; try again later";
/// The thread ends by itself at `DEADLINE` unless the bus does not accept.
const PATIENCE: Duration = Duration::from_secs(session_link::DEADLINE.as_secs() + 5);
const FAILED: &str = "the session is not opened: td-web could not ask the desktop";
const DRIVEN: &str =
    "not asked: a session's link is the person's to follow, not the control seam's";

/// A link handed over on a thread that still runs, the window's one: no
/// other starts until it ends, so a stalled bus holds no more than it.
pub(super) struct Asked {
    answer: Receiver<Answer>,
    /// When the status row is to say that it is stuck; none once it has.
    pub(super) patience: Option<Instant>,
}

/// A session's link, or what to say of one that is none.
pub(super) type Named = Result<td_alloc::BudgetString, &'static str>;

impl App {
    /// The session's link that `text`, an address the person typed or a link
    /// they followed, is; none when it goes on as any address does.
    pub(super) fn named_session(&self, text: &str) -> Option<Named> {
        let link = session_link::named(text)?;
        Some(link.and_then(|link| {
            td_alloc::BudgetString::copy(self.renderer.budget(), link).map_err(|_| FAILED)
        }))
    }

    /// `named_session` for laid link `link`.
    pub(super) fn linked_session(&self, link: usize) -> Option<Named> {
        let laid = self.current.laid()?;
        let &(node, _) = self.current.view.ring(laid).get(link)?;
        if self.page_link_chooser(node) == Chooser::Script {
            return None;
        }
        self.named_session(laid.tree().href(node)?)
    }

    /// Hands a session's link to the desktop, which asks the person: one at
    /// a time, on a thread of its own. One left waiting ends with td-web,
    /// and its card with it. Whether the desktop was asked.
    pub(super) fn open_session(&mut self, named: Named) -> bool {
        if self.driven {
            self.refuse_driven_session();
            return false;
        }
        let said = named.and_then(|link| {
            if let Some(asked) = &self.session {
                return Err(asked.patience.map_or(STALLED, |_| ASKED));
            }
            let opener = self.opener;
            let (send, answer) = mpsc::channel();
            std::thread::Builder::new()
                .spawn(move || {
                    let _ = send.send(opener.open(&link));
                })
                .map_err(|_| FAILED)?;
            self.session = Some(Asked {
                answer,
                patience: Instant::now().checked_add(PATIENCE),
            });
            Ok(ASKING)
        });
        let asked = said.is_ok();
        self.message = Some(Cow::Borrowed(said.unwrap_or_else(|why| why)));
        self.redraw = true;
        asked
    }

    /// A program drives td-web, and only the person raises the question.
    pub(super) fn refuse_driven_session(&mut self) {
        self.message = Some(Cow::Borrowed(DRIVEN));
        self.redraw = true;
    }

    /// Takes the desktop's answer, once it came. A terminal that opens, or a
    /// card the person closed, says so itself. One said to be stuck ends
    /// without a word more.
    pub(super) fn settle_session(&mut self) {
        let Some(asked) = &mut self.session else {
            return;
        };
        let answer = match asked.answer.try_recv() {
            Ok(answer) => answer,
            Err(TryRecvError::Empty) => {
                if asked.patience.is_some_and(|until| Instant::now() >= until) {
                    asked.patience = None;
                    self.message = Some(Cow::Borrowed(STALLED));
                    self.redraw = true;
                }
                return;
            }
            Err(TryRecvError::Disconnected) => Answer::Refused(FAILED),
        };
        let told = asked.patience.is_none();
        self.session = None;
        self.redraw = true;
        if matches!(&self.message, Some(Cow::Borrowed(said)) if [ASKING, ASKED].contains(said)) {
            self.message = None;
        }
        if let (Answer::Refused(why), false) = (answer, told) {
            self.message = Some(Cow::Borrowed(why));
        }
    }
}
