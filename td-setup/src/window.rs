//! The installer window: a `td_ui` client that presents the wizard's pages
//! over a Wayland toplevel. From welcome it asks the installation service
//! for eligible disks and lists them, or says why it cannot; a chosen disk
//! leads to the settings form, whose time zones the service supplies, and
//! the completed form to the service's review of it; from the review it asks
//! the service to execute the confirmed review and follows the installation's
//! progress to its outcome. A device-bound installation's outcome waits
//! on its recovery key: the window shows it, as digits and a QR code, and
//! the person says it was kept before the service makes the disk bootable;
//! no part of it is typed. It owns no Wayland objects of its own, so its
//! `Tag` is the empty `Object`; the seat and its devices are the client's.

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use td_install::installation_plan::{Candidate, Contents, Destination, Plan, Settings, Storage};

use td_ui::client::{run, App, Client, Handled, KeyboardEvent, Tag};
use td_ui::font::Font;
use td_ui::keyboard::Stroke;
use td_ui::keys::{self, Overlay, Section, Step};
use td_ui::pointer;
use td_ui::raster::{Composition, Draw, Primitive, Raster, Scale, Surface, CHROME};
use td_ui::theme_file::Kept;
use td_ui::wayland::{connect, endpoint};
use td_ui::wire::Message;

use crate::destination::DestinationPage;
use crate::evidence::{self, field, Proof};
use crate::nav::{Go, Nav, Steps};
use crate::outcome::Ending;
use crate::outcome::{CompletionPage, Progress, ProgressPage};
use crate::recovery::{self, Key, RecoveryPage};
use crate::review::ReviewPage;
use crate::service::{Answer, Service, Stage, Standing, SOCKET};
use crate::settings::{Draft, TIME_ZONE};
use crate::welcome::Welcome;
use std::io::Write;

type Result<T> = std::result::Result<T, String>;

fn error(value: impl std::fmt::Display) -> String {
    value.to_string()
}

/// How long a page must have been shown, in milliseconds, before its
/// buttons take a press: longer than a double click's second press.
const SETTLE: u64 = 500;

/// The default toplevel extent, used until the compositor configures one.
const DEFAULT_SIZE: (usize, usize) = (800, 600);

/// The installer owns no Wayland objects of its own.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Object {}

impl Tag for Object {
    fn retired(self) -> bool {
        match self {}
    }
}

struct Window {
    client: Client<Object>,
    font: Font,
    /// The outline face the live window draws its text in.
    typeface: Option<td_ui::typeface::Typeface>,
    /// The theme the live window paints in and the file it is kept in.
    theme: Kept,
    /// The key list `keys::CHORD` shows over the page.
    key_list: Overlay,
    size: (usize, usize),
    dirty: bool,
    front: Front,
    /// The boot evidence, when the command line asks for it.
    proof: Option<Proof>,
    /// The turn loop's time before the event in hand, for arming repeat.
    clock: u64,
    /// The pointer's last position on the surface, in surface pixels.
    pointer: (i64, i64),
    /// The page and button a left press went down on, which its release
    /// over the same button on the same page activates.
    pressed: Option<(Page, Target)>,
    /// What the last presented frame showed: its page, step buttons and
    /// the turn-loop time that page was first shown. Buttons are hit only
    /// as shown, and not before `SETTLE` has passed.
    shown: Option<(Page, Steps, u64)>,
    shown_review: Option<([u8; 32], bool)>,
    /// None discards the rest of a refused wheel frame.
    wheel: Option<pointer::Wheel>,
}

/// A button the pointer can press: a step button, or a completion
/// page's ending.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Target {
    Step(Go),
    End(Ending),
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Page {
    Unlock,
    Welcome,
    /// Asked for disks; no answer yet.
    Waiting,
    /// No service, or the connection to it ended.
    Unavailable,
    Refused(&'static str),
    Destinations,
    /// Account and regional settings for the selected disk.
    Settings,
    /// The service's review of the proposal, which holds the disk's claim.
    Review,
    /// Consent, the installation's progress, or an outcome not known.
    Progress(Progress),
    /// A device-bound installation's recovery key, asked for, shown, or
    /// past showing and waiting to be said kept.
    Recovery(KeyStep),
    /// The service reported the installation complete.
    Complete,
}

/// Where the recovery key's showing stands.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum KeyStep {
    /// Asked for; not yet here.
    Asking,
    Shown,
    /// Not shown again: Return says it was kept.
    Kept,
}

/// A request sent to the service whose answer is awaited.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Asked {
    Unlock,
    Disks,
    Zones,
    Review,
    Withdraw,
    Execute,
    Status,
    End,
    RecoveryKey,
    Acknowledge,
}

/// Where the completion page's restart or power-off stands; each asked
/// variant names the ending asked for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Power {
    Offered,
    /// Return was pressed; the request is not yet sent.
    Wanted(Ending),
    Sent(Ending),
    /// The supervisor accepted it; the session is ending.
    Accepted(Ending),
    Refused(&'static str),
    /// The connection is gone, and only welcome connects: nothing here can
    /// ask any more.
    Unavailable,
    /// The connection ended with the ending asked for and unanswered: the
    /// supervisor may have accepted it, its teardown ending the connection.
    Unknown(Ending),
}

/// What the wizard knows of the service's time zone catalog.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Catalog {
    Unasked,
    Listed,
    Refused(&'static str),
}

/// The evdev code of the left pointer button.
const BUTTON_LEFT: u32 = 272;

/// What a key asks of the window beyond the wizard's own state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    None,
    /// Stop waiting: the outstanding request, and its connection, go.
    Abandon,
}

/// The keys `Wizard::key` takes on each page, for the window's key list;
/// the settings form's own are `settings`'.
const WELCOME_KEYS: &[(&str, &str)] = &[
    ("Return", "new installation: erase the selected disk"),
    ("r", "reinstall an existing system and keep personal files"),
];
const DISK_KEYS: &[(&str, &str)] = &[
    ("Up/Down", "select the disk above or below"),
    ("click", "select the disk under the pointer"),
    (
        "PageUp/PageDown",
        "page through the selected disk's identity",
    ),
    ("Return", "continue with the selected disk to the settings"),
    (
        "Escape",
        "return to welcome; while the disks are awaited, stop asking",
    ),
];
const SETTINGS_KEYS: &[(&str, &str)] = &[("Escape", "back to the disks, keeping the drafts")];
const TIME_ZONE_KEYS: &[(&str, &str)] = &[
    ("Return", "ask the installer service to review the form"),
    ("Escape", "back to the disks, keeping the drafts"),
];
const REVIEW_KEYS: &[(&str, &str)] = &[
    ("PageUp/PageDown", "page through the review's details"),
    (
        "Return",
        "confirm this review and start installation; twice for a disk that does not look empty",
    ),
    (
        "u",
        "where offered, review the same installation without encryption",
    ),
    (
        "e",
        "where offered, review it encrypted to this computer again",
    ),
    ("Escape", "withdraw the review and go back to the settings"),
];
const CONSENT_KEYS: &[(&str, &str)] = &[("Escape", "request cancellation before writing starts")];
const RECOVERY_KEYS: &[(&str, &str)] =
    &[("Return", "go on once the key is written down or scanned")];
const KEPT_KEYS: &[(&str, &str)] = &[
    ("Return", "say the key is kept; the installation completes"),
    ("Escape", "show the recovery key again"),
];
const COMPLETE_KEYS: &[(&str, &str)] = &[
    ("Left/Up", "choose restart"),
    ("Right/Down", "choose power off"),
    ("Tab/S-Tab", "move to the other button"),
    (
        "Return",
        "do it; remove the installation media once it has restarted or powered off",
    ),
];

/// Shown on completion while an ending is asked for.
fn asking(ending: Ending) -> &'static str {
    match ending {
        Ending::Restart => "Asking the installer service to restart the computer\u{2026}",
        Ending::PowerOff => "Asking the installer service to power off the computer\u{2026}",
    }
}
/// Shown on completion once the supervisor accepted an ending.
fn ending_notice(ending: Ending) -> &'static str {
    match ending {
        Ending::Restart => "Restarting\u{2026}",
        Ending::PowerOff => "Powering off\u{2026}",
    }
}
/// Shown on completion once an asked ending's answer cannot come.
fn unknown_notice(ending: Ending) -> &'static str {
    match ending {
        Ending::Restart => "The computer may be restarting; if it does not, restart it yourself.",
        Ending::PowerOff => {
            "The computer may be powering off; if it does not, power it off yourself."
        }
    }
}
/// An ending's name in the page state.
fn ending_name(ending: Ending) -> &'static str {
    match ending {
        Ending::Restart => "restart",
        Ending::PowerOff => "poweroff",
    }
}
/// Shown on completion once nothing can ask for an ending.
const POWER_UNAVAILABLE: &str =
    "The installer service has ended; restart or power off the computer yourself.";

/// Shown on settings while a proposal is with the service.
const REVIEWING: &str = "Asking the installer service for a review\u{2026}";
/// Shown on review while execute is with the service.
const SEEKING: &str = "Starting the confirmed installation\u{2026}";
/// Answers the first Return on the review of a disk that does not look empty.
const LOOK: &str = "This disk does not look empty. Press Return once more to erase it.";
/// Shown once the key is said kept, while that is with the service.
const ACKNOWLEDGING: &str = "Telling the installer service the key is kept\u{2026}";
/// How often the service's state is asked for while consent is sought or
/// the installation runs, in milliseconds.
const POLL: u64 = 500;

/// The wizard's navigation over the service's answers. A selected disk is
/// a list index and a draft is typed text, not claims: the service
/// rechecks everything it is sent, and only its review is shown for
/// review.
struct Wizard {
    unlock_entry: Option<crate::service::Entry>,
    challenge: Option<[u8; 32]>,
    unlock_send: bool,
    preserve: bool,
    /// The person chose unencrypted storage on a review; kept, as the
    /// drafts are, for every later proposal until chosen otherwise.
    unencrypted: bool,
    reinstall: Option<Destination>,
    page: Page,
    disks: Vec<Candidate>,
    selected: Option<usize>,
    first: usize,
    detail: usize,
    asked: Option<Asked>,
    catalog: Catalog,
    draft: Draft,
    /// A proposal not yet sent.
    proposal: Option<(Destination, Settings)>,
    /// Whether the review of the proposal last sent is still wanted. Only
    /// a send sets it, so a review answers its own proposal, never one
    /// made after it was given up.
    awaited: bool,
    /// What became of the last proposal, shown on settings.
    notice: Option<&'static str>,
    /// The review shown, and its detail page.
    plan: Option<Box<Plan>>,
    review_page: usize,
    /// A review to release, by its nonce, once nothing is outstanding.
    withdraw: Option<[u8; 32]>,
    /// The review to execute, once nothing is outstanding.
    execute: Option<Box<Plan>>,
    /// The review execute was sent for, until its outcome is known or it
    /// is withdrawn; while it is set a lost connection is an unknown
    /// outcome, never merely an unavailable service.
    executing: Option<[u8; 32]>,
    /// Whether the review's first Return named what the disk holds.
    looked: bool,
    /// What became of the last execute, shown on review.
    review_notice: Option<&'static str>,
    /// Whether the service's state is due to be asked for.
    poll_due: bool,
    /// The review the withdraw last sent names.
    withdrawing: Option<[u8; 32]>,
    /// The complete installation's review, which an ending names.
    completed: Option<[u8; 32]>,
    /// The completion page's selected button.
    choice: Ending,
    power: Power,
    /// The device-bound installation's recovery key, in memory only and
    /// zeroed on drop, from its arrival until the service takes its
    /// acknowledgement or the connection ends; it may be shown again until
    /// then.
    recovery: Option<Key>,
    /// Whether the key was asked for: the service sends it once.
    key_asked: bool,
    /// The key was said kept; the acknowledgement is not yet sent.
    acknowledge: bool,
    /// Whether the acknowledgement is with the service, unanswered.
    acknowledging: bool,
    /// Whether the service took the acknowledgement: the installation is
    /// finishing, and the key is never asked for again.
    acknowledged: bool,
}

impl Wizard {
    fn new() -> Self {
        Self {
            unlock_entry: None,
            challenge: None,
            unlock_send: false,
            preserve: false,
            unencrypted: false,
            reinstall: None,
            page: Page::Welcome,
            disks: Vec::new(),
            selected: None,
            first: 0,
            detail: 0,
            asked: None,
            catalog: Catalog::Unasked,
            draft: Draft::default(),
            proposal: None,
            awaited: false,
            notice: None,
            plan: None,
            review_page: 0,
            withdraw: None,
            execute: None,
            executing: None,
            review_notice: None,
            looked: false,
            poll_due: false,
            withdrawing: None,
            completed: None,
            choice: Ending::Restart,
            power: Power::Offered,
            recovery: None,
            key_asked: false,
            acknowledge: false,
            acknowledging: false,
            acknowledged: false,
        }
    }

    fn key(&mut self, chord: &str) -> Action {
        match (&self.page, chord) {
            (Page::Unlock, "Escape") => {
                self.awaited = false;
                self.unlock_entry = None;
                self.unlock_send = false;
                self.withdraw = self.challenge.take();
                self.page = Page::Destinations;
            }
            (Page::Unlock, "Return") if self.asked.is_none() && self.unlock_entry.is_some() => {
                if !self
                    .unlock_entry
                    .as_ref()
                    .is_some_and(|entry| recovery::valid_entry(entry.as_bytes()))
                {
                    self.notice = Some("Enter the complete saved recovery key.");
                    return Action::None;
                }
                self.unlock_send = true;
                self.notice = Some("Unlocking the existing installation...");
            }
            (Page::Unlock, _) => {
                if self.asked.is_none() && !self.unlock_send {
                    if let Some(entry) = &mut self.unlock_entry {
                        if chord == "Backspace" {
                            entry.pop();
                        } else if chord.len() == 1
                            && chord.bytes().all(|b| b.is_ascii_digit() || b == b'-')
                        {
                            if let Some(byte) = chord.bytes().next() {
                                let _ = entry.push(byte);
                            }
                        }
                    }
                }
            }

            // A new installation starts with the probes' storage.
            (Page::Welcome, "Return") => {
                self.preserve = false;
                self.unencrypted = false;
                self.page = Page::Waiting;
            }
            (Page::Welcome, "r") => {
                self.preserve = true;
                self.page = Page::Waiting;
            }
            (Page::Welcome, _) => {}
            (Page::Waiting, "Escape") => {
                // The connection goes, and with it any review it held. If an
                // execute's outcome was not yet settled, it may be installing.
                self.page = if self.executing.take().is_some() {
                    Page::Progress(Progress::Unknown)
                } else {
                    Page::Welcome
                };
                self.asked = None;
                self.withdraw = None;
                self.withdrawing = None;
                return Action::Abandon;
            }
            // An open chooser list takes every key, Escape and Return
            // included, until it closes.
            (Page::Settings, _) if self.draft.is_open() => {
                if self.draft.key(chord) && !self.reviewing() {
                    self.notice = None;
                }
            }
            // Back keeps the drafts and the disk they were for; a review
            // still coming is released when it comes.
            (Page::Settings, "Escape") => {
                self.page = Page::Destinations;
                self.proposal = None;
                self.awaited = false;
                self.notice = None;
            }
            (Page::Settings, "Return") if self.draft.focused() == TIME_ZONE => self.propose(),
            (Page::Settings, _) => {
                if self.draft.key(chord) && !self.reviewing() {
                    self.notice = None;
                }
            }
            // Back from review releases it, and the disk's claim; an execute
            // not yet sent goes, and one sent is answered before the release.
            (Page::Review, "Escape") => {
                self.withdraw = self.plan.take().map(|plan| *plan.nonce());
                self.execute = None;
                self.review_notice = None;
                self.review_page = 0;
                self.page = if self.preserve {
                    Page::Destinations
                } else {
                    Page::Settings
                };
            }
            (Page::Review, "Return") => {
                if self.questions() && !self.looked {
                    self.looked = true;
                    self.review_notice = Some(LOOK);
                } else if self.execute.is_none() && self.executing.is_none() {
                    self.execute = self.plan.clone();
                    self.review_notice = Some(SEEKING);
                }
            }
            // The other storage, where the review offers it: the review is
            // withdrawn as Escape withdraws it, and the installation it
            // reviewed, not the drafts edited since, proposed again with the
            // new choice. Shift or Caps Lock sends the capital.
            (Page::Review, "u" | "U" | "e" | "E") => {
                let unencrypted = chord.eq_ignore_ascii_case("u");
                if let Some(plan) = self.plan.clone().filter(|_| self.offers(unencrypted)) {
                    self.unencrypted = unencrypted;
                    self.key("Escape");
                    if !self.reviewing() {
                        self.proposal = Some((plan.destination().clone(), plan.settings().clone()));
                        self.notice = Some(REVIEWING);
                    }
                }
            }
            // Leaving the starting page withdraws the review; until that is
            // confirmed the outcome stays the execute's.
            (Page::Progress(Progress::Consent), "Escape") => {
                self.withdraw = self.executing;
                self.plan = None;
                self.review_page = 0;
                self.page = if self.preserve {
                    Page::Destinations
                } else {
                    Page::Settings
                };
            }
            // The key, once written down or scanned, is said kept on a
            // step of its own, so one press never passes it unseen; Escape
            // shows it again until the acknowledgement is sent. Nothing
            // here leaves the installation.
            (Page::Recovery(KeyStep::Shown), "Return") => {
                self.page = Page::Recovery(KeyStep::Kept);
            }
            (Page::Recovery(KeyStep::Kept), "Escape") if !self.acknowledged_out() => {
                self.page = Page::Recovery(KeyStep::Shown);
            }
            (Page::Recovery(KeyStep::Kept), "Return") => {
                if !self.acknowledged_out() {
                    self.acknowledge = true;
                }
            }
            (Page::Recovery(_), _) => {}
            // Only a complete installation's own review ends the session,
            // once asked, or again after a refusal.
            // The buttons sit Restart then Power off: arrows choose one,
            // Tab and S-Tab move to the other.
            (Page::Complete, "Up" | "Left") if self.endable() => self.choice = Ending::Restart,
            (Page::Complete, "Down" | "Right") if self.endable() => self.choice = Ending::PowerOff,
            (Page::Complete, "Tab" | "S-Tab") if self.endable() => {
                self.choice = match self.choice {
                    Ending::Restart => Ending::PowerOff,
                    Ending::PowerOff => Ending::Restart,
                };
            }
            (Page::Complete, "Return") if self.endable() => {
                self.power = Power::Wanted(self.choice);
            }
            // Nothing here undoes an installation or hides its outcome.
            (Page::Progress(_) | Page::Complete, _) => {}
            (Page::Review, "PageDown") => self.review_page = self.review_page.saturating_add(1),
            (Page::Review, "PageUp") => self.review_page = self.review_page.saturating_sub(1),
            (Page::Review, _) => {}
            (_, "Escape") => self.page = Page::Welcome,
            (Page::Destinations, "Return") if self.preserve && self.selected.is_some() => {
                if !self.reviewing() {
                    self.reinstall = self.chosen().map(|listed| &listed.disk).cloned();
                }
            }
            (Page::Destinations, "Return") if self.selected.is_some() => {
                self.page = if self.preserve {
                    Page::Destinations
                } else {
                    Page::Settings
                };
                if matches!(self.catalog, Catalog::Refused(_)) {
                    self.catalog = Catalog::Unasked;
                }
            }
            (Page::Destinations, "Down") => {
                self.select(self.selected.map_or(0, |index| index.saturating_add(1)));
            }
            (Page::Destinations, "Up") => {
                self.select(self.selected.map_or(0, |index| index.saturating_sub(1)));
            }
            (Page::Destinations, "PageDown") => {
                self.detail = self.detail.saturating_add(1);
            }
            (Page::Destinations, "PageUp") => {
                self.detail = self.detail.saturating_sub(1);
            }
            _ => {}
        }
        Action::None
    }

    /// The pages' keys for the window's list, as `key` and the drafts take
    /// them, the shown page's first: the time zone's before the rest of
    /// the form's while its row has the focus.
    fn key_sections(&self) -> Vec<Section> {
        let mut settings = Section::new("Settings", SETTINGS_KEYS);
        let fields = crate::settings::FIELD_KEYS.iter().copied().map(keys::row);
        settings.rows.extend(fields);
        let mut zone = Section::new("Time zone", TIME_ZONE_KEYS);
        let zones = crate::settings::ZONE_KEYS.iter().copied().map(keys::row);
        zone.rows.extend(zones);
        // Only the open time zone list's keys: closed, its section would
        // repeat the time zone's, and the layout's list is the form's row.
        let zone_open = self.draft.is_open() && self.draft.focused() == TIME_ZONE;
        let list = zone_open.then(|| Section::new("Time zone list", crate::settings::LIST_KEYS));
        let mut sections = vec![
            Some(Section::new("Welcome", WELCOME_KEYS)),
            Some(Section::new("Disks", DISK_KEYS)),
            Some(settings),
            Some(zone),
            Some(Section::new("Review", REVIEW_KEYS)),
            Some(Section::new("Consent", CONSENT_KEYS)),
            Some(Section::new("Complete", COMPLETE_KEYS)),
            Some(Section::new("Recovery key", RECOVERY_KEYS)),
            // Once said kept, neither of its keys acts.
            (!self.acknowledged_out()).then(|| Section::new("Keep the key", KEPT_KEYS)),
            list,
        ];
        let leads: &[usize] = match &self.page {
            Page::Welcome => &[0],
            Page::Waiting | Page::Unavailable | Page::Refused(_) | Page::Destinations => &[1],
            Page::Settings if zone_open => &[9, 3, 2],
            Page::Settings if self.draft.focused() == TIME_ZONE => &[3, 2],
            Page::Settings => &[2],
            Page::Review => &[4],
            Page::Progress(Progress::Consent) => &[5],
            Page::Complete if self.endable() => &[6],
            Page::Complete => &[],
            Page::Recovery(KeyStep::Shown) => &[7],
            Page::Recovery(KeyStep::Kept) => &[8],
            // These take no key.
            Page::Unlock | Page::Progress(_) | Page::Recovery(KeyStep::Asking) => &[],
        };
        let mut ordered = Vec::with_capacity(sections.len());
        ordered.extend(
            leads
                .iter()
                .filter_map(|&lead| sections.get_mut(lead).and_then(Option::take)),
        );
        ordered.extend(sections.into_iter().flatten());
        ordered
    }

    /// The shown page's step buttons: Back where Escape steps back, Next
    /// where Return steps on, each named for what it does there, and Next
    /// pressable only when Return would do something now.
    fn steps(&self) -> Steps {
        const BACK: Option<&str> = Some("Back");
        match &self.page {
            Page::Unlock => Steps {
                back: BACK,
                next: Some(("Unlock", self.asked.is_none() && !self.unlock_send)),
            },
            Page::Welcome => crate::nav::WELCOME,
            Page::Waiting | Page::Unavailable | Page::Refused(_) => Steps {
                back: BACK,
                next: None,
            },
            Page::Destinations => Steps {
                back: BACK,
                next: Some(("Next", self.selected.is_some())),
            },
            Page::Settings => Steps {
                back: BACK,
                next: Some(("Review", !self.reviewing())),
            },
            Page::Review => Steps {
                back: BACK,
                next: Some((
                    if self.preserve {
                        "Reinstall"
                    } else if self.looked {
                        "Erase disk"
                    } else {
                        "Install"
                    },
                    self.execute.is_none() && self.executing.is_none(),
                )),
            },
            Page::Progress(Progress::Consent) => Steps {
                back: Some("Withdraw"),
                next: None,
            },
            Page::Recovery(KeyStep::Shown) => Steps {
                back: None,
                next: Some(("Next", true)),
            },
            Page::Recovery(KeyStep::Kept) => Steps {
                back: (!self.acknowledged_out()).then_some("Back"),
                next: Some(("Done", !self.acknowledged_out())),
            },
            Page::Progress(_) | Page::Recovery(KeyStep::Asking) | Page::Complete => {
                Steps::default()
            }
        }
    }

    /// Welcome chooses reinstall or fresh install. Elsewhere Back is
    /// the page's Escape and Next its Return, but
    /// on settings Next asks for the review from whichever field has the
    /// focus, as Return on the time zone does.
    fn go(&mut self, go: Go) -> Action {
        match (go, &self.page) {
            (Go::Back, Page::Welcome) => self.key("r"),
            (Go::Back, _) => self.key("Escape"),
            (Go::Next, Page::Settings) => {
                self.propose();
                Action::None
            }
            (Go::Next, _) => self.key("Return"),
        }
    }

    fn select(&mut self, index: usize) {
        if index < self.disks.len() && self.selected != Some(index) {
            self.selected = Some(index);
            self.detail = 0;
        }
    }

    fn chosen(&self) -> Option<&Candidate> {
        self.selected.and_then(|index| self.disks.get(index))
    }

    /// What the reviewed disk was listed as holding. One no longer listed is
    /// not known to be empty.
    fn contents(&self) -> &Contents {
        self.plan
            .as_ref()
            .and_then(|plan| {
                self.disks
                    .iter()
                    .find(|listed| listed.disk == *plan.destination())
            })
            .map_or(&Contents::Unknown, |listed| &listed.contents)
    }

    /// Whether the review erases a disk that does not look empty, which its
    /// first Return only points out.
    fn questions(&self) -> bool {
        !self.preserve && self.plan.is_some() && *self.contents() != Contents::Empty
    }

    /// The review, and whether what the disk holds was pointed out.
    fn reviewed(&self) -> Option<([u8; 32], bool)> {
        self.plan.as_ref().map(|plan| (*plan.nonce(), self.looked))
    }

    /// Whether the shown review offers the other storage, `unencrypted`
    /// or encrypted, before any execute: a fresh device-bound review
    /// offers unencrypted, and one unencrypted by choice offers
    /// device-bound again. Where the probes failed, nothing is offered.
    fn offers(&self, unencrypted: bool) -> bool {
        let Some(plan) = &self.plan else {
            return false;
        };
        let chosen = crate::review::Disclosure::of(plan.storage(), plan.basis());
        !self.preserve
            && self.execute.is_none()
            && self.executing.is_none()
            && if unencrypted {
                chosen == crate::review::Disclosure::DeviceBound
            } else {
                chosen == crate::review::Disclosure::Chosen
            }
    }

    /// Whether a proposal is queued or its review still wanted.
    fn reviewing(&self) -> bool {
        self.proposal.is_some() || self.reinstall.is_some() || self.awaited
    }

    /// Whether the acknowledgement is queued or with the service.
    fn acknowledged_out(&self) -> bool {
        self.acknowledge || self.acknowledging
    }

    /// Forgets the recovery key, zeroing it, and its acknowledgement: the
    /// installation has moved past its phase, or the connection that
    /// carried it ended.
    fn end_recovery(&mut self) {
        self.recovery = None;
        self.key_asked = false;
        self.acknowledge = false;
        self.acknowledging = false;
        self.acknowledged = false;
    }

    /// Proposes the selected disk with the drafts, once they are complete
    /// and no proposal is pending. One given up but still with the service
    /// is answered, and released, before this one is sent.
    fn propose(&mut self) {
        if self.reviewing() {
            return;
        }
        if let Some(missing) = self.draft.missing() {
            self.notice = Some(missing);
            return;
        }
        let Some(disk) = self.chosen().map(|listed| &listed.disk) else {
            return;
        };
        let [username, hostname, keyboard, zone] = self.draft.values();
        match Settings::new(username, hostname, keyboard, zone) {
            Ok(settings) => {
                self.proposal = Some((disk.clone(), settings));
                self.notice = Some(REVIEWING);
            }
            Err(_) => self.notice = Some("These settings cannot be proposed."),
        }
    }

    /// The request the wizard needs next, once nothing is outstanding: a
    /// review to release first, then what the shown page waits on.
    fn wanted(&self) -> Option<Asked> {
        if self.asked.is_some() {
            return None;
        }
        if self.withdraw.is_some() {
            return Some(Asked::Withdraw);
        }
        match (&self.page, self.catalog) {
            (Page::Unlock, _) if self.unlock_send => Some(Asked::Unlock),
            (Page::Destinations, _) if self.reinstall.is_some() => Some(Asked::Review),
            (Page::Waiting, _) => Some(Asked::Disks),
            (Page::Settings, Catalog::Unasked) => Some(Asked::Zones),
            (Page::Settings, _) if self.proposal.is_some() => Some(Asked::Review),
            (Page::Review, _) if self.execute.is_some() => Some(Asked::Execute),
            (Page::Complete, _) if matches!(self.power, Power::Wanted(_)) => Some(Asked::End),
            (Page::Recovery(KeyStep::Asking), _) if !self.key_asked => Some(Asked::RecoveryKey),
            (Page::Recovery(_), _) if self.acknowledge => Some(Asked::Acknowledge),
            _ if self.poll_due && self.executing.is_some() && self.following() => {
                Some(Asked::Status)
            }
            _ => None,
        }
    }

    /// The service's answer to what was asked; disks the wizard no longer
    /// waits for are dropped, a catalog is kept for when settings are
    /// shown again, and a review no longer wanted is released.
    fn answered(&mut self, answer: std::result::Result<Answer, String>) {
        match (self.asked.take(), answer) {
            (_, Err(_)) => self.lost(),
            (Some(Asked::Disks), Ok(Answer::Destinations(disks))) if self.page == Page::Waiting => {
                self.disks = disks;
                self.selected = None;
                self.first = 0;
                self.detail = 0;
                self.page = Page::Destinations;
            }
            (Some(Asked::Disks), Ok(Answer::Refused(reason))) if self.page == Page::Waiting => {
                self.page = Page::Refused(reason);
            }
            (Some(Asked::Zones), Ok(Answer::Timezones(zones))) => {
                self.draft.offer(zones);
                self.catalog = Catalog::Listed;
            }
            (Some(Asked::Zones), Ok(Answer::Refused(reason))) => {
                self.catalog = Catalog::Refused(reason);
            }
            (Some(Asked::Review) | Some(Asked::Unlock), Ok(Answer::Unlock(nonce, retry))) => {
                if self.awaited && (self.page == Page::Destinations || self.page == Page::Unlock) {
                    self.awaited = false;
                    self.challenge = Some(nonce);
                    self.unlock_send = false;
                    self.unlock_entry = crate::service::Entry::new().ok();
                    self.notice = retry
                        .then_some("The recovery key did not unlock this installation. Try again.");
                    self.page = Page::Unlock;
                } else {
                    self.withdraw = Some(nonce);
                }
            }
            (Some(Asked::Review) | Some(Asked::Unlock), Ok(Answer::Reviewed(plan))) => {
                if std::mem::take(&mut self.awaited)
                    && (self.page == Page::Settings
                        || ((self.page == Page::Destinations || self.page == Page::Unlock)
                            && self.preserve))
                {
                    if self.preserve
                        && self.chosen().map(|listed| &listed.disk) != Some(plan.destination())
                    {
                        self.withdraw = Some(*plan.nonce());
                        self.unlock_entry = None;
                        self.page = Page::Refused("The reviewed disk changed.");
                        return;
                    }
                    self.unlock_entry = None;
                    self.challenge = None;
                    self.unlock_send = false;
                    self.notice = None;
                    self.plan = Some(plan);
                    self.looked = false;
                    self.review_page = 0;
                    self.page = Page::Review;
                } else {
                    self.withdraw = Some(*plan.nonce());
                }
            }
            (Some(Asked::Review) | Some(Asked::Unlock), Ok(Answer::Refused(reason)))
                if self.awaited =>
            {
                self.awaited = false;
                self.unlock_entry = None;
                self.challenge = None;
                self.notice = Some(reason);
                if self.preserve {
                    self.page = Page::Refused(reason);
                }
            }
            // An execute answered after the review was left is the
            // release's to settle.
            (Some(Asked::Execute), Ok(Answer::Standing(standing))) if self.page == Page::Review => {
                self.review_notice = None;
                self.follow(standing);
            }
            // Abandoned before the release was sent: the claim is already
            // released, and the release would find no review.
            (
                Some(Asked::Execute),
                Ok(Answer::Standing(Standing::Review {
                    nonce,
                    stage: Stage::Abandoned(_),
                })),
            ) if self.executing == Some(nonce) => {
                self.executing = None;
                if self.withdraw == Some(nonce) {
                    self.withdraw = None;
                }
            }
            // Refused with the review still held: it may be executed again.
            (Some(Asked::Execute), Ok(Answer::Refused(reason))) => {
                self.executing = None;
                if self.page == Page::Review {
                    self.review_notice = Some(reason);
                }
            }
            // The service holds no review: nothing to execute or release.
            (Some(Asked::Execute), Ok(Answer::Unheld(reason))) => {
                self.withdraw = None;
                self.unheld(reason);
            }
            // It holds another review, with its claim: the review shown is
            // released, and the release of a nonce it does not hold ends
            // the connection, which ends that review.
            (Some(Asked::Execute), Ok(Answer::Stale(reason))) => {
                self.withdraw = self.withdraw.or(self.executing);
                self.unheld(reason);
            }
            (Some(Asked::Status), Ok(Answer::Standing(standing))) if self.following() => {
                self.follow(standing)
            }
            // A state asked for before the prompt was left does not bring it
            // back; an end it reports for the executed review settles that.
            (Some(Asked::Status), Ok(Answer::Standing(Standing::Review { nonce, stage })))
                if self.executing == Some(nonce) =>
            {
                match stage {
                    Stage::Abandoned(_) => {
                        self.executing = None;
                        if self.withdraw == Some(nonce) {
                            self.withdraw = None;
                        }
                    }
                    Stage::Complete | Stage::Failed(_) => {
                        if self.withdraw == Some(nonce) {
                            self.withdraw = None;
                        }
                        self.follow(Standing::Review { nonce, stage });
                    }
                    Stage::Reviewed
                    | Stage::AwaitingConsent
                    | Stage::Running(_)
                    | Stage::Recovery => {}
                }
            }
            (Some(Asked::RecoveryKey), Ok(Answer::RecoveryKey(key))) => {
                self.recovery = Some(key);
                if self.page == Page::Recovery(KeyStep::Asking) {
                    self.page = Page::Recovery(KeyStep::Shown);
                }
            }
            // Acknowledged: the key is no longer needed here, and the
            // service goes on to make the disk bootable; status says how
            // that ends.
            (Some(Asked::Acknowledge), Ok(Answer::Acknowledged)) => {
                self.end_recovery();
                self.acknowledged = true;
                self.page = Page::Progress(Progress::Finishing);
            }
            (Some(Asked::End), Ok(Answer::Ending(ending))) => self.power = Power::Accepted(ending),
            (Some(Asked::End), Ok(Answer::Refused(reason))) => {
                self.power = Power::Refused(reason);
            }
            (Some(Asked::Withdraw), Ok(Answer::Withdrawn)) => {
                let released = self.withdrawing.take();
                if released.is_some() && self.executing == released {
                    self.executing = None;
                }
            }
            _ => {}
        }
    }

    /// Execute found the review shown not held: back to settings, saying
    /// why.
    fn unheld(&mut self, reason: &'static str) {
        self.executing = None;
        self.plan = None;
        self.review_notice = None;
        if matches!(self.page, Page::Review | Page::Settings) {
            self.notice = Some(reason);
            self.page = if self.preserve {
                Page::Destinations
            } else {
                Page::Settings
            };
        }
    }

    /// Whether completion may ask for an ending: once, or again after a
    /// refusal, while the connection lasts.
    fn endable(&self) -> bool {
        self.completed.is_some() && matches!(self.power, Power::Offered | Power::Refused(_))
    }

    /// Whether the shown page follows an installation's state. The
    /// recovery key's pages do not: its phase has no deadline and changes
    /// only with what this window sends.
    fn following(&self) -> bool {
        matches!(
            self.page,
            Page::Progress(Progress::Consent | Progress::Running(_) | Progress::Finishing)
        )
    }

    /// Follows the state of the review execute was sent for. Only that
    /// review's own report moves on; any other state, idle included, is
    /// an outcome the installer cannot know.
    fn follow(&mut self, standing: Standing) {
        let (review, stage) = match standing {
            Standing::Review { nonce, stage } if self.executing == Some(nonce) => {
                (Some(nonce), stage)
            }
            _ => (None, Stage::Reviewed),
        };
        if stage == Stage::Complete {
            self.completed = review;
            self.choice = Ending::Restart;
            self.power = Power::Offered;
        }
        let page = match stage {
            Stage::AwaitingConsent => Page::Progress(Progress::Consent),
            Stage::Running(phase) => Page::Progress(Progress::Running(phase)),
            Stage::Complete => Page::Complete,
            Stage::Failed(failure) => Page::Progress(Progress::Failed(failure)),
            // Ended before any write: the claim is released, and a new
            // review may be proposed.
            Stage::Abandoned(reason) => {
                self.notice = Some(reason);
                if self.preserve {
                    Page::Destinations
                } else {
                    Page::Settings
                }
            }
            Stage::Reviewed => Page::Progress(Progress::Unknown),
            // The service stays in the phase after the acknowledgement,
            // until the disk is made bootable.
            Stage::Recovery if self.acknowledged => Page::Progress(Progress::Finishing),
            Stage::Recovery => match self.page {
                Page::Recovery(step) => Page::Recovery(step),
                _ if self.recovery.is_some() => Page::Recovery(KeyStep::Shown),
                _ => Page::Recovery(KeyStep::Asking),
            },
        };
        if !matches!(
            stage,
            Stage::AwaitingConsent | Stage::Running(_) | Stage::Recovery
        ) {
            self.executing = None;
            self.plan = None;
            self.review_page = 0;
            self.end_recovery();
        }
        self.page = page;
    }

    /// The service is gone; a listed disk was its observation, and a
    /// review its claim, so they go too. The drafts stay, and so does a
    /// catalog already listed.
    fn lost(&mut self) {
        self.unlock_entry = None;
        self.challenge = None;
        self.unlock_send = false;
        self.disks.clear();
        self.selected = None;
        self.first = 0;
        self.detail = 0;
        self.asked = None;
        self.proposal = None;
        self.awaited = false;
        self.notice = None;
        self.plan = None;
        self.review_page = 0;
        self.withdraw = None;
        self.execute = None;
        self.review_notice = None;
        self.poll_due = false;
        if self.catalog != Catalog::Listed {
            self.catalog = Catalog::Unasked;
        }
        self.withdrawing = None;
        // Lost before the acknowledgement reached the service, the
        // recovery key's phase ends with the installer: a service still
        // running withdraws the installation, but one that stopped made no
        // withdrawal, and only its own report of failure 6 says which.
        // Lost once the acknowledgement was sent, or taken, the outcome is
        // unknown.
        let unconfirmed = matches!(self.page, Page::Recovery(_)) && !self.acknowledging;
        self.end_recovery();
        // After execute, or once progress is shown, the service may still
        // be installing: the outcome is unknown, never merely unavailable.
        // A reported completion or failure stands.
        let reported = matches!(
            self.page,
            Page::Complete | Page::Progress(Progress::Failed(_) | Progress::Unconfirmed)
        );
        // Completion can no longer ask for an ending; one asked for may
        // still be under way.
        if self.page == Page::Complete {
            self.power = match self.power {
                Power::Accepted(ending) => Power::Accepted(ending),
                Power::Sent(ending) | Power::Unknown(ending) => Power::Unknown(ending),
                Power::Offered | Power::Wanted(_) | Power::Refused(_) | Power::Unavailable => {
                    Power::Unavailable
                }
            };
        }
        if reported {
            self.executing = None;
        } else if unconfirmed {
            self.executing = None;
            self.page = Page::Progress(Progress::Unconfirmed);
        } else if self.executing.take().is_some() || matches!(self.page, Page::Progress(_)) {
            self.page = Page::Progress(Progress::Unknown);
        } else if self.page != Page::Welcome {
            self.page = Page::Unavailable;
        }
    }

    /// Records a request as sent.
    fn sent(&mut self, asked: Asked) {
        self.asked = Some(asked);
        match asked {
            Asked::Review | Asked::Unlock => self.awaited = true,
            Asked::Status => self.poll_due = false,
            Asked::RecoveryKey => self.key_asked = true,
            Asked::Acknowledge => {
                self.acknowledge = false;
                self.acknowledging = true;
            }
            _ => {}
        }
    }

    /// The shown page's state for the boot evidence: which page, and on
    /// the destination, settings and review pages what the person chose.
    fn state(&self) -> String {
        let mut state = String::from("page=");
        match &self.page {
            Page::Unlock => state.push_str("unlock"),
            Page::Welcome => state.push_str("welcome"),
            Page::Waiting => state.push_str("waiting"),
            Page::Unavailable => state.push_str("unavailable"),
            Page::Refused(_) => state.push_str("refused"),
            Page::Destinations => {
                state.push_str("destinations");
                field(&mut state, "disks", &self.disks.len().to_string());
                let selected = self
                    .selected
                    .and_then(|index| self.disks.get(index))
                    .map_or("-", |listed| listed.disk.name());
                field(&mut state, "selected", selected);
            }
            Page::Settings => {
                let [username, hostname, _, zone] = self.draft.values();
                state.push_str("settings");
                field(&mut state, "field", &self.draft.focused().to_string());
                field(&mut state, "username", username);
                field(&mut state, "hostname", hostname);
                field(&mut state, "seek", self.draft.seek());
                field(&mut state, "zone", zone);
                // A review left is released only once the service says so.
                let releasing = self.withdraw.is_some() || self.withdrawing.is_some();
                field(
                    &mut state,
                    "withdrawal",
                    if releasing { "pending" } else { "none" },
                );
            }
            Page::Review => {
                state.push_str("review");
                if let Some(plan) = &self.plan {
                    let settings = plan.settings();
                    field(&mut state, "disk", plan.destination().name());
                    field(&mut state, "username", settings.username());
                    field(&mut state, "hostname", settings.hostname());
                    field(&mut state, "zone", settings.timezone());
                    // The storage the review names, and the probes it
                    // follows.
                    let basis = plan.basis();
                    let storage = match plan.storage() {
                        Storage::Unencrypted => "unencrypted",
                        Storage::DeviceBound => "device-bound",
                    };
                    field(&mut state, "storage", storage);
                    let found = |passed: bool| if passed { "found" } else { "missing" };
                    field(&mut state, "tpm", found(basis.tpm()));
                    field(&mut state, "console", found(basis.keyboard_console()));
                    // The disclosure set the page shows, by name.
                    field(
                        &mut state,
                        "disclosure",
                        crate::review::Disclosure::of(plan.storage(), basis).tag(),
                    );
                    if self.questions() {
                        let looked = if self.looked { "again" } else { "ask" };
                        field(&mut state, "erase", looked);
                    }
                }
            }
            Page::Progress(Progress::Consent) => state.push_str("consent"),
            Page::Progress(Progress::Running(_)) => state.push_str("running"),
            Page::Progress(Progress::Finishing) => state.push_str("finishing"),
            // Never a digit of the key.
            Page::Recovery(step) => {
                state.push_str("recovery");
                let step = match step {
                    KeyStep::Asking => "asking",
                    KeyStep::Shown => "shown",
                    KeyStep::Kept => "kept",
                };
                field(&mut state, "step", step);
            }
            Page::Progress(Progress::Failed(_)) => state.push_str("failed"),
            Page::Progress(Progress::Unknown) => state.push_str("unknown"),
            Page::Progress(Progress::Unconfirmed) => state.push_str("unconfirmed"),
            Page::Complete => {
                state.push_str("complete");
                field(&mut state, "choice", ending_name(self.choice));
                let end = match self.power {
                    Power::Offered => "offered".to_string(),
                    Power::Wanted(ending) | Power::Sent(ending) => {
                        format!("asked-{}", ending_name(ending))
                    }
                    Power::Accepted(ending) => format!("accepted-{}", ending_name(ending)),
                    Power::Refused(_) => "refused".to_string(),
                    Power::Unavailable => "unavailable".to_string(),
                    Power::Unknown(ending) => format!("unknown-{}", ending_name(ending)),
                };
                field(&mut state, "end", &end);
            }
        }
        state
    }

    /// Shown in the time zone row while it has no zone.
    fn zone_hint(&self) -> Option<&'static str> {
        match self.catalog {
            Catalog::Listed => None,
            Catalog::Unasked => Some("Reading the time zones\u{2026}"),
            Catalog::Refused(reason) => Some(reason),
        }
    }
}

/// The wizard and its connection: what keys and answers do to both.
struct Front {
    wizard: Wizard,
    /// The connection to the installation service, once asked.
    service: Option<Service>,
    /// When the service's state may next be asked for, in turn-loop time.
    next_poll: u64,
    /// The turn loop's time at the last poll.
    now: u64,
}

impl Front {
    fn new() -> Self {
        Self {
            wizard: Wizard::new(),
            service: None,
            next_poll: 0,
            now: 0,
        }
    }

    /// While the wizard follows an installation, asks for the service's
    /// state at most every `POLL` milliseconds, counted from each ask.
    fn poll(&mut self, now: u64) {
        self.now = now;
        if self.wizard.following() && now >= self.next_poll {
            self.wizard.poll_due = true;
            self.request(None);
        }
    }

    fn key(&mut self, chord: &str, intake: &Path) {
        let action = self.wizard.key(chord);
        self.act(action, intake);
    }

    /// A step button, as its key would be.
    fn go(&mut self, go: Go, intake: &Path) {
        let action = self.wizard.go(go);
        self.act(action, intake);
    }

    fn act(&mut self, action: Action, intake: &Path) {
        match action {
            // A hung service cannot hold the window: the person leaves it.
            Action::Abandon => self.service = None,
            Action::None => self.request(Some(intake)),
        }
    }

    /// Sends the request the wizard wants, connecting first for disks;
    /// only welcome starts a connection, and every later request rides
    /// the one that listed the disks.
    fn request(&mut self, intake: Option<&Path>) {
        let Some(asked) = self.wizard.wanted() else {
            return;
        };
        let service = match (&mut self.service, intake) {
            (Some(service), _) => service,
            (None, Some(intake)) if asked == Asked::Disks => match Service::connect(intake) {
                Ok(service) => self.service.insert(service),
                Err(why) => return self.lost(&why),
            },
            (None, _) => return self.lost("the installer service connection ended"),
        };
        if service.pending() {
            return;
        }
        // A review execute or withdraw names, recorded once the request is
        // handed to the worker.
        let mut names = None;
        let sent = match asked {
            Asked::Disks => service.destinations(),
            Asked::Zones => service.timezones(),
            Asked::Review if self.wizard.reinstall.is_some() => {
                match self.wizard.reinstall.take() {
                    Some(disk) => service.reinstall(disk),
                    None => return,
                }
            }
            Asked::Review => match self.wizard.proposal.take() {
                Some((disk, settings)) => service.propose(disk, settings, self.wizard.unencrypted),
                None => return,
            },
            Asked::Withdraw => match self.wizard.withdraw.take() {
                Some(nonce) => {
                    names = Some(nonce);
                    service.withdraw(nonce)
                }
                None => return,
            },
            Asked::Execute => match self.wizard.execute.take() {
                Some(plan) => {
                    names = Some(*plan.nonce());
                    service.execute(*plan)
                }
                None => return,
            },
            Asked::Unlock => match (self.wizard.challenge, self.wizard.unlock_entry.take()) {
                (Some(nonce), Some(entry)) => {
                    self.wizard.unlock_send = false;
                    service.unlock(nonce, entry)
                }
                _ => return,
            },
            Asked::Status => service.status(),
            Asked::End => match (self.wizard.completed, self.wizard.power) {
                (Some(nonce), Power::Wanted(ending)) => service.end(nonce, ending),
                _ => return,
            },
            Asked::RecoveryKey => match self.wizard.executing {
                Some(nonce) => service.recovery_key(nonce),
                None => return,
            },
            Asked::Acknowledge => match self.wizard.executing {
                Some(nonce) => service.acknowledge_recovery(nonce),
                None => return,
            },
        };
        match sent {
            Ok(()) => {
                match asked {
                    Asked::Execute => self.wizard.executing = names,
                    Asked::Withdraw => self.wizard.withdrawing = names,
                    Asked::Status => self.next_poll = self.now.saturating_add(POLL),
                    Asked::End => {
                        if let Power::Wanted(ending) = self.wizard.power {
                            self.wizard.power = Power::Sent(ending);
                        }
                    }
                    _ => {}
                }
                self.wizard.sent(asked);
            }
            Err(why) => self.lost(&why),
        }
    }

    /// Takes the service's answer, if one arrived, and says whether it did.
    fn receive(&mut self) -> bool {
        let Some(answer) = self.service.as_mut().and_then(Service::poll) else {
            return false;
        };
        match answer {
            Err(why) => self.lost(&why),
            answer => {
                self.wizard.answered(answer);
                self.request(None);
            }
        }
        true
    }

    fn lost(&mut self, why: &str) {
        let _ = writeln!(std::io::stderr(), "td-setup: installer service: {why}");
        self.service = None;
        self.wizard.lost();
    }
}

/// Whether a held key repeats `chord` on a page: moving through a list,
/// the form or a page of detail, and deleting or typing text, a space
/// included. Return, Escape and the window's own chords act once a press,
/// so holding one never advances, leaves or asks the service anything
/// twice. A key repeats while held whether or not its page moves.
fn repeats(chord: &str) -> bool {
    let mut chars = chord.chars();
    matches!(
        chord,
        "Up" | "Down" | "Left" | "Right" | "PageUp" | "PageDown" | "Backspace" | "Delete"
    ) || matches!(
        (chars.next(), chars.next()),
        (Some(typed), None) if typed == ' ' || typed.is_ascii_graphic()
    )
}

/// A translated press: its key, for arming repeat, and its stroke.
fn keyboard_chord(event: KeyboardEvent) -> Result<Option<(u32, Stroke)>> {
    match event {
        KeyboardEvent::Key { key, stroke, .. } => Ok(Some((key, stroke))),
        KeyboardEvent::Keymap(Err(detail)) => Err(format!("keyboard keymap: {detail}")),
        _ => Ok(None),
    }
}

impl Window {
    fn new(stream: UnixStream, temporary: PathBuf, proof: bool) -> Result<Self> {
        Ok(Self {
            client: Client::new(stream, temporary)?,
            font: td_ui::font::pinned()?,
            typeface: None,
            theme: Kept::default(),
            key_list: Overlay::default(),
            size: DEFAULT_SIZE,
            dirty: true,
            front: Front::new(),
            proof: proof.then(Proof::default),
            clock: 0,
            pointer: (0, 0),
            pressed: None,
            shown: None,
            shown_review: None,
            wheel: Some(pointer::Wheel::default()),
        })
    }

    /// Says the shown page's state once the window holds the keyboard.
    /// The evidence is the oracle's, so a failed write is the oracle's to
    /// notice, never the wizard's.
    fn say(&mut self) {
        let Some(proof) = self.proof.as_mut() else {
            return;
        };
        // Focused, its modifiers current and its keymap loaded: a key the
        // compositor sends now is one the wizard can read.
        let input = self.client.input();
        let focused =
            self.client.focus_serial().is_some() && input.synchronized && input.map.is_some();
        if let Some(line) = proof.due(focused) {
            let _ = std::io::stderr().lock().write_all(line.as_bytes());
        }
    }

    /// Takes the service's answer, if one arrived.
    fn receive(&mut self) {
        if self.front.receive() {
            self.dirty = true;
        }
    }

    fn initialize(&mut self) -> Result<()> {
        self.client.set_title("Install td")?;
        self.client.set_app_id("td-setup")?;
        self.client.commit()
    }

    fn event(&mut self, message: Message) -> Result<()> {
        match self.client.handle(&message, self.clock)? {
            Handled::Done => Ok(()),
            Handled::FrameDone => {
                if let Some(proof) = self.proof.as_mut() {
                    proof.frame_done();
                }
                Ok(())
            }
            Handled::Bound => self.initialize(),
            Handled::Configure { size, serial } => {
                if let Some((width, height)) = size {
                    // A zero axis keeps the current extent; a negative one is
                    // protocol-illegal, so treat it the same rather than cast
                    // it to a huge width.
                    let (current_w, current_h) = self.size;
                    self.size = (
                        if width <= 0 {
                            current_w
                        } else {
                            width as usize
                        },
                        if height <= 0 {
                            current_h
                        } else {
                            height as usize
                        },
                    );
                    self.dirty = true;
                    let surface = self.surface()?;
                    self.key_list.lay_out(surface);
                }
                self.client.acknowledge(serial)
            }
            Handled::CloseRequested => {
                self.client.close();
                Ok(())
            }
            Handled::GlobalRemoved { required: true, .. } => {
                Err("required Wayland global was removed".into())
            }
            Handled::Capabilities {
                keyboard: false, ..
            }
            | Handled::SeatRemoved => Err("installer keyboard is unavailable".into()),
            // Only translated keyboard presses navigate the live pages.
            Handled::Keyboard(event) => match keyboard_chord(event)? {
                Some((key, stroke)) => self.press(key, stroke),
                None => Ok(()),
            },
            Handled::Pointer(event) => {
                self.pointer(event);
                Ok(())
            }
            Handled::GlobalRemoved { .. }
            | Handled::Capabilities { .. }
            | Handled::Clipboard(_)
            | Handled::Primary(_) => Ok(()),
            Handled::Unhandled => Err(format!(
                "unexpected Wayland event {}:{}",
                message.object, message.opcode
            )),
        }
    }

    /// The surface the window paints at its current extent.
    fn surface(&self) -> Result<Surface> {
        let (width, height) = self.size;
        Surface::new(width, height, Scale::new(1).map_err(error)?).map_err(error)
    }

    /// A left press closes an open key list, as its title bar says, and
    /// reaches nothing else; otherwise it is the page's click at the
    /// pointer's last position, or a step button's press, which its
    /// release activates. Motion only moves that position, the wheel
    /// scrolls an open chooser list, and the rest is ignored.
    fn pointer(&mut self, event: pointer::Event) {
        match event {
            // Coordinates arrive in 24.8 fixed point.
            pointer::Event::Enter { x, y, .. } | pointer::Event::Motion(x, y) => {
                self.pointer = (i64::from(x).div_euclid(256), i64::from(y).div_euclid(256));
            }
            pointer::Event::Button {
                button: BUTTON_LEFT,
                pressed: true,
                ..
            } => {
                self.pressed = None;
                // A key held through the press stops repeating, so it
                // reaches no page once the list is gone.
                if self.key_list.press() != Step::Kept {
                    self.client.cancel_repeat();
                    self.dirty = true;
                } else if self.click() {
                    // A key held through it would walk away from what
                    // was clicked.
                    self.client.cancel_repeat();
                    self.dirty = true;
                } else {
                    let page = self.front.wizard.page.clone();
                    self.pressed = self.target().map(|target| (page, target));
                }
            }
            // A button acts on the release over the one pressed, so a
            // press dragged off it does nothing.
            pointer::Event::Button {
                button: BUTTON_LEFT,
                pressed: false,
                ..
            } => {
                if let Some((page, target)) = self.pressed.take() {
                    if page == self.front.wizard.page && self.target() == Some(target) {
                        self.activate(target);
                    }
                }
            }
            pointer::Event::Leave(_) => {
                self.pressed = None;
                self.wheel = Some(pointer::Wheel::default());
            }
            pointer::Event::Axis(..)
            | pointer::Event::Discrete(..)
            | pointer::Event::Source(_)
            | pointer::Event::Stop(_) => {
                if self
                    .wheel
                    .as_mut()
                    .is_some_and(|wheel| wheel.try_update(event).is_err())
                {
                    self.wheel = None;
                }
            }
            // The wheel scrolls only an open chooser list, and not under
            // the key list.
            pointer::Event::Frame => {
                let (rows, _) = self.wheel.get_or_insert_default().frame();
                let draft = &mut self.front.wizard.draft;
                if rows != 0
                    && !self.key_list.is_open()
                    && self.front.wizard.page == Page::Settings
                    && draft.scroll(rows)
                {
                    self.dirty = true;
                }
            }
            _ => {}
        }
    }

    /// The enabled button under the pointer on the shown page.
    fn target(&self) -> Option<Target> {
        let surface = self.surface().ok()?;
        let (x, y) = self.pointer;
        let wizard = &self.front.wizard;
        // Only what the frame on screen showed, unchanged since, and only
        // once its page has been shown long enough to be seen: a double
        // click's second press lands on the page the first one opened.
        let (page, steps, since) = self.shown.as_ref()?;
        if (wizard.page == Page::Review && !self.review_confirmable())
            || *page != wizard.page
            || *steps != wizard.steps()
            || self.clock < since + SETTLE
        {
            return None;
        }
        if wizard.page == Page::Complete {
            return wizard
                .endable()
                .then(|| CompletionPage::new(surface)?.hit(x, y))
                .flatten()
                .map(Target::End);
        }
        Nav::new(surface, wizard.steps())?
            .hit(x, y)
            .map(Target::Step)
    }

    /// Notes what a presented frame showed: the page and its buttons, or
    /// nothing when the page did not fit. A page shown again keeps the
    /// time it was first shown.
    fn presented(&mut self, page: bool) {
        let wizard = &self.front.wizard;
        let review = wizard.reviewed().filter(|_| wizard.page == Page::Review);
        let since = match &self.shown {
            Some((shown, _, since)) if *shown == wizard.page && review == self.shown_review => {
                *since
            }
            _ => self.clock,
        };
        self.shown = page.then(|| (wizard.page.clone(), wizard.steps(), since));
        self.shown_review = if page { review } else { None };
    }

    fn review_confirmable(&self) -> bool {
        let shown = self.front.wizard.reviewed();
        shown.is_some()
            && shown == self.shown_review
            && self.shown.as_ref().is_some_and(|(page, _, since)| {
                *page == Page::Review && self.clock.saturating_sub(*since) >= SETTLE
            })
    }

    /// Whether the step that says the recovery key is not shown again has
    /// been painted for `SETTLE`: a second Return pressed with the first,
    /// a double tap or a bouncing key, never acknowledges a key the person
    /// did not see that step for.
    fn kept_settled(&self) -> bool {
        self.shown.as_ref().is_some_and(|(page, _, since)| {
            *page == Page::Recovery(KeyStep::Kept) && self.clock.saturating_sub(*since) >= SETTLE
        })
    }

    /// A button's action: a step button's as its key's, an ending chosen
    /// and asked for as Return on it would.
    fn activate(&mut self, target: Target) {
        // A held key's repeat would act on the page the button leads to.
        self.client.cancel_repeat();
        match target {
            Target::Step(go) => self.front.go(go, Path::new(SOCKET)),
            Target::End(ending) => {
                self.front.wizard.choice = ending;
                self.front.key("Return", Path::new(SOCKET));
            }
        }
        self.dirty = true;
    }

    /// A left press on the page at the pointer: on the destination step
    /// a listed disk's row selects that disk, as Up and Down would. The
    /// hit uses the first row the last frame showed, not one a pending
    /// move would reveal. True when the page changed or took the press.
    fn click(&mut self) -> bool {
        let Ok(surface) = self.surface() else {
            return false;
        };
        let (x, y) = self.pointer;
        let wizard = &mut self.front.wizard;
        // On settings a click focuses a field or works a chooser's list;
        // while a list is open every click is the list's, so none reaches
        // a button under it.
        if wizard.page == Page::Settings {
            let open = wizard.draft.is_open();
            let hit = wizard
                .draft
                .page(surface, wizard.zone_hint(), wizard.notice)
                .and_then(|page| page.hit(x, y));
            let changed = wizard.draft.click(hit);
            if changed && !wizard.reviewing() {
                wizard.notice = None;
            }
            return changed || open;
        }
        if wizard.page != Page::Destinations {
            return false;
        }
        let hit = DestinationPage::new_with_first(surface, &wizard.disks, None, wizard.first, 0)
            .and_then(|page| page.hit(x, y));
        match hit {
            Some(index) if wizard.selected != Some(index) => {
                wizard.select(index);
                true
            }
            _ => false,
        }
    }

    /// A translated press: its chord, and repeat armed for `key` at the
    /// turn's clock when the keymap repeats the key and the chord may.
    fn press(&mut self, key: u32, stroke: Stroke) -> Result<()> {
        let held = stroke.repeat;
        if self.chord(stroke.chord)? && held && !self.client.closed() {
            self.client.arm(key, self.clock);
        }
        Ok(())
    }

    /// A chord from the seat's keyboard. The theme chord is the window's,
    /// never a page's, and asks the service for nothing; so is
    /// `keys::CHORD`, which opens the key list, and while that is open it
    /// takes every other chord and no page hears one. True when a held
    /// key may repeat the chord: the list's while it scrolls, a page's
    /// for the keys `repeats` names.
    fn chord(&mut self, chord: String) -> Result<bool> {
        if self.front.wizard.page == Page::Unlock {
            let mut bytes = chord.into_bytes();
            if let Ok(chord) = std::str::from_utf8(&bytes) {
                self.front.key(chord, Path::new(SOCKET));
            }
            crate::service::scrub_entry(&mut bytes);
            self.dirty = true;
            return Ok(false);
        }
        // A key between a press and its release leaves nothing to act on.
        self.pressed = None;
        let mut repeat = false;
        if chord == td_ui::theme::CHORD {
            if let Err(why) = self.theme.advance() {
                let _ = writeln!(std::io::stderr(), "td-setup: {why}");
            }
        } else if self.key_list.is_open() {
            let surface = self.surface()?;
            match self.key_list.key(&chord, surface) {
                Step::Kept => return Ok(false),
                Step::Moved => repeat = true,
                Step::Closed => {}
            }
        } else if chord == keys::CHORD {
            let surface = self.surface()?;
            self.key_list
                .open(self.front.wizard.key_sections(), surface);
        } else {
            if chord == "Return"
                && ((self.front.wizard.page == Page::Review && !self.review_confirmable())
                    || (self.front.wizard.page == Page::Recovery(KeyStep::Kept)
                        && !self.kept_settled()))
            {
                return Ok(false);
            }
            // A review's storage choice waits for the review to settle, as
            // Return does, so a letter typed or held across the page change
            // never changes what is reviewed, and it acts once a press.
            if self.front.wizard.page == Page::Review
                && matches!(chord.as_str(), "u" | "U" | "e" | "E")
            {
                if !self.review_confirmable() {
                    return Ok(false);
                }
                self.front.key(&chord, Path::new(SOCKET));
                self.dirty = true;
                return Ok(false);
            }
            repeat = repeats(&chord);
            self.front.key(&chord, Path::new(SOCKET));
        }
        self.dirty = true;
        Ok(repeat)
    }

    fn draw(&mut self) -> Result<()> {
        if !self.dirty || !self.client.can_present() {
            return Ok(());
        }
        let (width, height) = self.size;
        let surface = self.surface()?;
        let wizard = &mut self.front.wizard;
        let settings = match &wizard.page {
            Page::Settings => Some(
                wizard
                    .draft
                    .page(surface, wizard.zone_hint(), wizard.notice),
            ),
            _ => None,
        };
        // A detail page past the last, as the surface lays it out, shows
        // the last and is kept.
        let review = match (&wizard.page, &wizard.plan) {
            (Page::Review, Some(plan)) => {
                let view = ReviewPage::new(surface, plan, wizard.contents(), wizard.review_page)
                    .or_else(|| {
                        let (_, pages) =
                            ReviewPage::new(surface, plan, wizard.contents(), 0)?.position();
                        ReviewPage::new(surface, plan, wizard.contents(), pages.checked_sub(1)?)
                    })
                    .map(|view| view.with_notice(wizard.review_notice));
                if let Some(view) = &view {
                    wizard.review_page = view.position().0;
                }
                Some(view)
            }
            _ => None,
        };
        // The destination step's page, built first so the list position
        // it settles on is kept for the next turn.
        let destination = match &wizard.page {
            Page::Unlock
            | Page::Welcome
            | Page::Settings
            | Page::Review
            | Page::Progress(_)
            | Page::Recovery(_)
            | Page::Complete => None,
            Page::Waiting => Some(DestinationPage::waiting(surface)),
            Page::Unavailable => Some(DestinationPage::unavailable(surface)),
            Page::Refused(reason) => Some(DestinationPage::refused(surface, reason)),
            Page::Destinations => Some(DestinationPage::new_with_first(
                surface,
                &wizard.disks,
                wizard.selected,
                wizard.first,
                wizard.detail,
            )),
        };
        if let (Page::Destinations, Some(Some(view))) = (&wizard.page, &destination) {
            wizard.first = view.first_visible();
            wizard.detail = view.detail_position().0;
        }
        // The key's display form and code, which the recovery page
        // borrows; both are zeroed when dropped.
        let shown = match (&wizard.page, &wizard.recovery) {
            (Page::Recovery(KeyStep::Shown), Some(key)) => Some((key.display(), key.code())),
            _ => None,
        };
        // Borrow the wiped entry directly; painting must not make a String
        // copy of the recovery key that outlives its secret buffer.
        let entry = wizard
            .unlock_entry
            .as_ref()
            .and_then(|entry| std::str::from_utf8(entry.as_bytes()).ok())
            .unwrap_or_default();
        let key_page = match wizard.page {
            Page::Unlock => Some(RecoveryPage::new(
                surface,
                recovery::Step::Unlock {
                    entry,
                    notice: wizard.notice,
                },
            )),
            Page::Recovery(step) => {
                let step = match (step, &shown) {
                    (KeyStep::Shown, Some((shown, code))) => recovery::Step::Shown {
                        key: shown.as_str(),
                        code: code.as_ref(),
                    },
                    (KeyStep::Kept, _) => recovery::Step::Kept {
                        notice: wizard.acknowledged_out().then_some(ACKNOWLEDGING),
                    },
                    (KeyStep::Asking | KeyStep::Shown, _) => recovery::Step::Asking,
                };
                Some(RecoveryPage::new(surface, step))
            }
            _ => None,
        };
        let outcome: Option<Option<Box<dyn Composition>>> = match wizard.page {
            Page::Progress(progress) => {
                // Consent to a device-bound review says the person returns
                // here for its recovery key.
                let key = wizard.plan.as_ref().is_some_and(|plan| {
                    plan.storage() == Storage::DeviceBound
                        && plan.mode() != td_install::installation_plan::Mode::Preserve
                });
                Some(
                    ProgressPage::new(surface, progress)
                        .map(|view| Box::new(view.with_recovery_key(key)) as Box<dyn Composition>),
                )
            }
            Page::Complete => {
                let notice = match wizard.power {
                    Power::Offered => None,
                    Power::Wanted(ending) | Power::Sent(ending) => Some(asking(ending)),
                    Power::Accepted(ending) => Some(ending_notice(ending)),
                    Power::Refused(reason) => Some(reason),
                    Power::Unavailable => Some(POWER_UNAVAILABLE),
                    Power::Unknown(ending) => Some(unknown_notice(ending)),
                };
                let choice = wizard.endable().then_some(wizard.choice);
                Some(CompletionPage::new(surface).map(|view| {
                    Box::new(view.with_notice(notice).with_choice(choice)) as Box<dyn Composition>
                }))
            }
            _ => None,
        };
        let nav = Nav::new(surface, wizard.steps());
        let Window {
            client,
            font,
            typeface,
            theme,
            key_list,
            ..
        } = self;
        // Whether the frame shows the page, not the too-small ground.
        let mut page = true;
        let presented = client.present(width, height, &mut |pixels| {
            let mut raster = Raster::new(pixels, font, surface, width * 4)
                .map_err(error)?
                .with_typeface(typeface.as_mut())
                .with_theme(theme.theme());
            let painted = match (&outcome, &settings, &review, &destination) {
                _ if key_page.is_some() => key_page
                    .as_ref()
                    .and_then(Option::as_ref)
                    .map(|view| raster.paint(view, surface.bounds()).map_err(error)),
                (Some(view), _, _, _) => view
                    .as_ref()
                    .map(|view| raster.paint(view.as_ref(), surface.bounds()).map_err(error)),
                (None, Some(view), _, _) => view
                    .as_ref()
                    .map(|view| raster.paint(view, surface.bounds()).map_err(error)),
                (None, None, Some(view), _) => view
                    .as_ref()
                    .map(|view| raster.paint(view, surface.bounds()).map_err(error)),
                (None, None, None, None) => Welcome::new(surface)
                    .map(|view| raster.paint(&view, surface.bounds()).map_err(error)),
                (None, None, None, Some(view)) => view
                    .as_ref()
                    .map(|view| raster.paint(view, surface.bounds()).map_err(error)),
            };
            let result = match painted {
                Some(result) => result,
                // Too small for the page: a plain chrome ground, never garbage.
                None => {
                    page = false;
                    raster.draw(Draw {
                        clip: surface.bounds(),
                        primitive: Primitive::Fill {
                            rect: surface.bounds(),
                            color: CHROME,
                        },
                    });
                    Ok(())
                }
            };
            // The step buttons over the page's footer row.
            if let (true, Some(nav)) = (page, &nav) {
                nav.emit(surface.bounds(), &mut |draw| raster.draw(draw));
            }
            // The key list, when open, is the last thing painted.
            key_list.emit(surface, surface.bounds(), &mut |draw| raster.draw(draw));
            result
        })?;
        if presented {
            self.dirty = false;
            self.presented(page);
            if let Some(proof) = self.proof.as_mut() {
                if page {
                    proof.drawn(self.front.wizard.state());
                } else {
                    proof.blank();
                }
            }
        }
        Ok(())
    }
}

impl App for Window {
    type Tag = Object;

    fn client(&mut self) -> &mut Client<Object> {
        &mut self.client
    }

    fn needs_descriptor(&self, _: &Message) -> Result<bool> {
        Ok(false)
    }

    fn descriptor_wait(&mut self) {}

    fn tick(&mut self, now: u64) -> Result<()> {
        self.clock = now;
        self.receive();
        Ok(())
    }

    fn event(&mut self, message: Message) -> Result<()> {
        Window::event(self, message)
    }

    /// Every turn ends here, idle or not, so an answer arriving while
    /// nothing else happens is still shown within a turn. A status sent
    /// from an answer counts its interval from this turn.
    fn end_turn(&mut self, now: u64, idle: bool) -> Result<()> {
        self.front.now = now;
        self.receive();
        // A page an answer brings in is shown from now, not from the last
        // input event, so its buttons settle from when it appears.
        self.clock = now;
        // An answer that leaves settings takes an open list with it.
        let wizard = &mut self.front.wizard;
        if wizard.page != Page::Settings && wizard.draft.shut() {
            self.dirty = true;
        }
        if self.front.wizard.executing.is_some() {
            self.front.poll(now);
        }
        self.say();
        // Queued releases and focus changes have settled; a repeat that
        // no longer applies stops, and the next press arms another.
        if idle && !self.client.closed() {
            if let Some(stroke) = self.client.repeat(now)? {
                // Only a list still open or a key `repeats` names hears
                // the clock; any other stroke is never delivered twice.
                let open = self.key_list.is_open();
                if !(open || repeats(&stroke.chord)) || !self.chord(stroke.chord)? {
                    self.client.cancel_repeat();
                }
            }
        }
        let wait = self.client.wait_ms(now);
        self.client
            .connection()
            .set_wait(std::time::Duration::from_millis(wait));
        Ok(())
    }

    fn draw(&mut self) -> Result<()> {
        Window::draw(self)
    }
}

/// Opens the installer window: resolves the display endpoint from the
/// environment, connects, and runs the turn loop presenting welcome, the
/// destination step, the settings step, the review, consent and the
/// installation's progress and outcome.
pub fn run_window() -> std::io::Result<()> {
    let work = || -> Result<()> {
        let endpoint = endpoint(
            std::env::var_os("WAYLAND_SOCKET"),
            std::env::var_os("WAYLAND_DISPLAY"),
            std::env::var_os("XDG_RUNTIME_DIR"),
        )?;
        // The evidence is the oracle's: a command line it cannot read
        // leaves it off, never the wizard.
        let proof = evidence::enabled(Path::new(evidence::CMDLINE)).unwrap_or_else(|why| {
            let _ = writeln!(std::io::stderr(), "td-setup: no boot evidence: {why}");
            false
        });
        let stream = connect(endpoint)?;
        let mut window = Window::new(stream, std::env::temp_dir(), proof)?;
        window.typeface = td_ui::pinned_face::load_or_note(
            "td-setup",
            std::env::var_os(td_ui::pinned_face::SETTING).as_deref(),
        );
        let (theme, notice) = Kept::host("td-setup");
        window.theme = theme;
        if let Some(notice) = notice {
            let _ = writeln!(std::io::stderr(), "td-setup: {notice}");
        }
        run(&mut window)
    };
    work().map_err(std::io::Error::other)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::outcome::Failure;
    use crate::service::tests::{
        holding, installing, intake, key, listing, recovering, silent, slow_catalog, KEY, SHOWN,
    };
    use std::time::{Duration, Instant};
    use td_install::installation_plan::DestinationObservation;

    fn disk(name: &str) -> Candidate {
        let disk = Destination::new(DestinationObservation {
            name,
            major: 254,
            minor: 0,
            sequence: 7,
            capacity: 16_000_000_000,
            sector: 512,
            removable: false,
            model: None,
            serial: None,
            wwid: None,
        })
        .unwrap();
        Candidate {
            disk,
            contents: Contents::Empty,
        }
    }

    /// Takes answers, as the turn loop's ends do, until `page`.
    fn settle(front: &mut Front, page: Page) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while front.wizard.page != page {
            assert!(Instant::now() < deadline, "{:?}", front.wizard.page);
            front.receive();
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn reinstall_skips_editable_settings_and_back_never_switches_to_erasure() {
        let mut wizard = Wizard::new();
        wizard.key("r");
        wizard.sent(Asked::Disks);
        wizard.answered(Ok(Answer::Destinations(vec![disk("vda")])));
        wizard.key("Down");
        wizard.key("Return");
        assert_eq!(wizard.wanted(), Some(Asked::Review));
        assert!(wizard.proposal.is_none());
        let destination = wizard.reinstall.take().unwrap();
        let settings = Settings::new("alice", "tdhost", "us", "Etc/UTC").unwrap();
        let plan = crate::service::tests::plan(&destination, &settings).preserving();
        wizard.sent(Asked::Review);
        wizard.answered(Ok(Answer::Reviewed(Box::new(plan.clone()))));
        assert_eq!(wizard.page, Page::Review);
        wizard.key("Return");
        assert_eq!(wizard.execute.as_deref(), Some(&plan));
        wizard.key("Escape");
        assert_eq!(wizard.page, Page::Destinations);
        assert!(wizard.preserve);
        assert!(wizard.execute.is_none());
        assert!(wizard.proposal.is_none());
    }

    #[test]
    fn recovery_entry_is_validated_kept_out_of_evidence_and_discarded_on_retry_and_back() {
        let mut wizard = Wizard::new();
        wizard.key("r");
        wizard.sent(Asked::Disks);
        wizard.answered(Ok(Answer::Destinations(vec![disk("vda")])));
        wizard.key("Down");
        wizard.key("Return");
        wizard.sent(Asked::Review);
        wizard.answered(Ok(Answer::Unlock([3; 32], false)));
        assert_eq!(wizard.page, Page::Unlock);
        wizard.key("Return");
        assert!(!wizard.unlock_send);
        wizard.key("Ctrl+v");
        assert!(wizard.unlock_entry.as_ref().unwrap().as_bytes().is_empty());
        for byte in KEY {
            wizard.key(&char::from(*byte).to_string());
        }
        assert!(recovery::valid_entry(
            wizard.unlock_entry.as_ref().unwrap().as_bytes()
        ));
        assert!(!wizard.state().contains(std::str::from_utf8(KEY).unwrap()));
        wizard.key("Return");
        assert_eq!(wizard.wanted(), Some(Asked::Unlock));
        wizard.sent(Asked::Unlock);
        wizard.answered(Ok(Answer::Unlock([4; 32], true)));
        assert!(wizard.unlock_entry.as_ref().unwrap().as_bytes().is_empty());
        assert_eq!(wizard.challenge, Some([4; 32]));
        wizard.key("Escape");
        assert!(wizard.unlock_entry.is_none());
        assert!(wizard.challenge.is_none());
        assert_eq!(wizard.withdraw, Some([4; 32]));
        assert_eq!(wizard.page, Page::Destinations);
    }

    #[test]
    fn recovery_back_ignores_late_unlock_and_review_replies() {
        for reviewed in [false, true] {
            let mut wizard = Wizard::new();
            wizard.preserve = true;
            wizard.page = Page::Unlock;
            wizard.challenge = Some([3; 32]);
            wizard.awaited = true;
            wizard.asked = Some(Asked::Unlock);
            wizard.disks = vec![disk("vda")];
            wizard.selected = Some(0);
            wizard.key("Escape");
            let settings = Settings::new("alice", "tdhost", "us", "Etc/UTC").unwrap();
            let plan = crate::service::tests::plan(&wizard.disks.first().unwrap().disk, &settings)
                .preserving();
            let nonce = if reviewed { *plan.nonce() } else { [4; 32] };
            wizard.answered(Ok(if reviewed {
                Answer::Reviewed(Box::new(plan))
            } else {
                Answer::Unlock(nonce, true)
            }));
            assert_eq!(wizard.page, Page::Destinations);
            assert_eq!(wizard.withdraw, Some(nonce));
            assert!(wizard.unlock_entry.is_none());
            assert!(wizard.plan.is_none());
        }
    }

    #[test]
    fn recovery_entry_uses_the_toolkits_backspace_spelling() {
        let mut wizard = Wizard::new();
        wizard.page = Page::Unlock;
        wizard.unlock_entry = Some(crate::service::Entry::new().unwrap());
        wizard.key("1");
        wizard.key("2");
        wizard.key("Backspace");
        assert_eq!(wizard.unlock_entry.as_ref().unwrap().as_bytes(), b"1");
    }

    #[test]
    fn enter_asks_the_service_and_escape_returns() {
        let mut wizard = Wizard::new();
        assert_eq!(wizard.key("Escape"), Action::None);
        assert_eq!(wizard.page, Page::Welcome);
        assert_eq!(wizard.wanted(), None);
        assert_eq!(wizard.key("Return"), Action::None);
        assert_eq!(wizard.page, Page::Waiting);
        assert_eq!(wizard.wanted(), Some(Asked::Disks));
        wizard.asked = Some(Asked::Disks);
        assert_eq!(wizard.wanted(), None);
        // Leaving the wait abandons the request.
        assert_eq!(wizard.key("Escape"), Action::Abandon);
        assert_eq!((&wizard.page, wizard.asked), (&Page::Welcome, None));
        // An answer the wizard stopped waiting for is dropped.
        wizard.answered(Ok(Answer::Destinations(vec![disk("vda")])));
        assert_eq!(wizard.page, Page::Welcome);
        wizard.key("Return");
        wizard.asked = Some(Asked::Disks);
        wizard.answered(Ok(Answer::Refused("the installer service is busy")));
        assert_eq!(wizard.page, Page::Refused("the installer service is busy"));
        assert_eq!(wizard.key("Escape"), Action::None);
        assert_eq!(wizard.page, Page::Welcome);
        assert!(matches!(
            keyboard_chord(KeyboardEvent::Keymap(Err("bad map".into()))),
            Err(why) if why == "keyboard keymap: bad map"
        ));
    }

    /// A wizard listing `vda` and `vdb`.
    fn listed() -> Wizard {
        let mut wizard = Wizard::new();
        wizard.key("Return");
        wizard.asked = wizard.wanted();
        wizard.answered(Ok(Answer::Destinations(vec![disk("vda"), disk("vdb")])));
        wizard
    }

    #[test]
    fn the_listed_disks_are_navigated_with_the_toolkit_chords() {
        let mut wizard = listed();
        assert_eq!(wizard.page, Page::Destinations);
        assert_eq!(wizard.selected, None);
        // Nothing selected, nothing to continue with.
        wizard.key("Return");
        assert_eq!(wizard.page, Page::Destinations);
        wizard.key("Up");
        assert_eq!(wizard.selected, Some(0));
        wizard.key("Down");
        wizard.key("Down");
        assert_eq!(wizard.selected, Some(1));
        wizard.key("PageDown");
        wizard.key("PageDown");
        assert_eq!(wizard.detail, 2);
        wizard.key("PageUp");
        assert_eq!(wizard.detail, 1);
        // Past either end the selection, and its identity page, stay.
        wizard.key("Down");
        assert_eq!((wizard.selected, wizard.detail), (Some(1), 1));
        // Moving the selection starts its identity at the first page.
        wizard.key("Up");
        assert_eq!((wizard.selected, wizard.detail), (Some(0), 0));
        wizard.key("PageDown");
        wizard.key("Up");
        assert_eq!((wizard.selected, wizard.detail), (Some(0), 1));
        // A lost service takes its observations with it.
        wizard.answered(Err("the installer service connection ended".into()));
        assert_eq!(wizard.page, Page::Unavailable);
        assert!(wizard.disks.is_empty());
        assert_eq!((wizard.selected, wizard.first, wizard.detail), (None, 0, 0));
    }

    #[test]
    fn a_chosen_disk_leads_to_settings_which_ask_for_the_catalog_once() {
        let mut wizard = listed();
        wizard.key("Down");
        wizard.key("Return");
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!(wizard.wanted(), Some(Asked::Zones));
        assert_eq!(wizard.zone_hint(), Some("Reading the time zones\u{2026}"));
        wizard.asked = Some(Asked::Zones);
        // Typing is the form's; Escape is back, keeping the drafts.
        for chord in ["a", "l", "Escape"] {
            wizard.key(chord);
        }
        assert_eq!(wizard.page, Page::Destinations);
        assert_eq!(wizard.draft.values()[0], "al");
        // The catalog that arrives meanwhile is kept and asked no more.
        wizard.answered(Ok(Answer::Timezones(crate::service::tests::zones())));
        assert_eq!(wizard.catalog, Catalog::Listed);
        wizard.key("Return");
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!(wizard.wanted(), None);
        assert_eq!(wizard.zone_hint(), None);
        assert_eq!(wizard.draft.values(), ["al", "", "us", "Etc/UTC"]);
        // Losing the service keeps the drafts and the catalog.
        wizard.answered(Err("the installer service connection ended".into()));
        assert_eq!(wizard.page, Page::Unavailable);
        assert_eq!(wizard.draft.values(), ["al", "", "us", "Etc/UTC"]);
        assert_eq!(wizard.catalog, Catalog::Listed);
    }

    #[test]
    fn a_catalog_refused_while_disks_wait_still_lets_them_be_asked() {
        let mut wizard = listed();
        wizard.key("Down");
        wizard.key("Return");
        wizard.asked = wizard.wanted();
        for chord in ["Escape", "Escape", "Return"] {
            wizard.key(chord);
        }
        assert_eq!(wizard.page, Page::Waiting);
        assert_eq!(wizard.wanted(), None);
        wizard.answered(Ok(Answer::Refused("the time zones could not be read")));
        // The refusal is the catalog's, not the disks'.
        assert_eq!(wizard.page, Page::Waiting);
        assert_eq!(
            wizard.catalog,
            Catalog::Refused("the time zones could not be read")
        );
        assert_eq!(wizard.wanted(), Some(Asked::Disks));
    }

    #[test]
    fn leaving_disks_queued_behind_the_catalog_abandons_both() {
        let mut wizard = listed();
        wizard.key("Down");
        wizard.key("Return");
        wizard.asked = wizard.wanted();
        for chord in ["Escape", "Escape", "Return"] {
            wizard.key(chord);
        }
        assert_eq!(wizard.key("Escape"), Action::Abandon);
        assert_eq!((&wizard.page, wizard.asked), (&Page::Welcome, None));
        assert_eq!(wizard.catalog, Catalog::Unasked);
        // A new connection asks for disks first, then the catalog afresh.
        wizard.key("Return");
        assert_eq!(wizard.wanted(), Some(Asked::Disks));
    }

    /// A wizard on settings for `vdb` with every field filled and the
    /// time zone focused.
    fn filled() -> Wizard {
        let mut wizard = listed();
        wizard.key("Down");
        wizard.key("Down");
        wizard.key("Return");
        wizard.asked = wizard.wanted();
        wizard.answered(Ok(Answer::Timezones(crate::service::tests::zones())));
        for chord in ["a", "l", "Tab", "h", "Tab", "Tab"] {
            wizard.key(chord);
        }
        wizard
    }

    fn reviewed(wizard: &Wizard) -> Box<Plan> {
        let (disk, settings) = wizard.proposal.as_ref().unwrap();
        Box::new(crate::service::tests::plan(disk, settings))
    }

    #[test]
    fn the_evidence_states_each_page_and_what_was_chosen() {
        let mut wizard = Wizard::new();
        assert_eq!(wizard.state(), "page=welcome");
        wizard.key("Return");
        assert_eq!(wizard.state(), "page=waiting");
        let mut wizard = listed();
        assert_eq!(wizard.state(), "page=destinations disks=2 selected=-");
        wizard.key("Down");
        wizard.key("Down");
        assert_eq!(wizard.state(), "page=destinations disks=2 selected=vdb");
        wizard.key("Return");
        assert_eq!(
            wizard.state(),
            "page=settings field=0 username= hostname= seek= zone= withdrawal=none"
        );
        let mut wizard = filled();
        wizard.key("e");
        wizard.key("u");
        assert_eq!(
            wizard.state(),
            "page=settings field=3 username=al hostname=h seek=eu zone=Europe/London \
             withdrawal=none"
        );
        wizard.key("Return");
        let plan = reviewed(&wizard);
        wizard.proposal = None;
        wizard.sent(Asked::Review);
        wizard.answered(Ok(Answer::Reviewed(plan)));
        assert_eq!(
            wizard.state(),
            "page=review disk=vdb username=al hostname=h zone=Europe/London \
             storage=unencrypted tpm=missing console=missing \
             disclosure=no-tpm-no-console"
        );
        // Back from review is pending until the service releases it.
        wizard.key("Escape");
        assert_eq!(
            wizard.state(),
            "page=settings field=3 username=al hostname=h seek=eu zone=Europe/London \
             withdrawal=pending"
        );
        assert_eq!(wizard.wanted(), Some(Asked::Withdraw));
        wizard.withdrawing = wizard.withdraw.take();
        wizard.sent(Asked::Withdraw);
        assert!(wizard.state().ends_with(" withdrawal=pending"));
        wizard.answered(Ok(Answer::Withdrawn));
        assert!(wizard.state().ends_with(" withdrawal=none"));
        wizard.page = Page::Review;
        for (page, state) in [
            (Page::Progress(Progress::Consent), "page=consent"),
            (Page::Progress(Progress::Unknown), "page=unknown"),
            (Page::Complete, "page=complete choice=restart end=offered"),
            (Page::Unavailable, "page=unavailable"),
            (Page::Refused("busy"), "page=refused"),
        ] {
            wizard.page = page;
            assert_eq!(wizard.state(), state);
        }
    }

    #[test]
    fn enter_on_the_time_zone_proposes_the_completed_form() {
        let mut wizard = listed();
        wizard.key("Down");
        wizard.key("Return");
        wizard.asked = wizard.wanted();
        wizard.answered(Ok(Answer::Timezones(crate::service::tests::zones())));
        // Enter elsewhere moves on; on the time zone it asks for what is
        // missing first.
        wizard.key("Return");
        assert_eq!(wizard.draft.focused(), 1);
        wizard.key("Tab");
        wizard.key("Tab");
        wizard.key("Return");
        assert_eq!(wizard.notice, Some("Enter a username before review."));
        assert_eq!(wizard.wanted(), None);
        // An edit clears it.
        wizard.key("Tab");
        wizard.key("a");
        assert_eq!(wizard.notice, None);
        let mut wizard = filled();
        wizard.key("Return");
        assert_eq!(wizard.notice, Some(REVIEWING));
        assert_eq!(wizard.wanted(), Some(Asked::Review));
        let (disk, settings) = wizard.proposal.clone().unwrap();
        assert_eq!(disk, wizard.disks.get(1).unwrap().disk);
        assert_eq!(settings, Settings::new("al", "h", "us", "Etc/UTC").unwrap());
        let plan = reviewed(&wizard);
        wizard.proposal = None;
        wizard.sent(Asked::Review);
        // A second Enter while the service reviews proposes nothing more.
        wizard.key("Return");
        assert!(wizard.proposal.is_none());
        wizard.answered(Ok(Answer::Reviewed(plan.clone())));
        assert_eq!(wizard.page, Page::Review);
        assert_eq!(wizard.plan, Some(plan.clone()));
        assert_eq!(wizard.notice, None);
        wizard.key("PageDown");
        wizard.key("PageDown");
        wizard.key("PageUp");
        assert_eq!(wizard.review_page, 1);
        // Enter asks to execute; back before it is sent drops that.
        wizard.key("Return");
        assert_eq!(wizard.wanted(), Some(Asked::Execute));
        assert_eq!(wizard.review_notice, Some(SEEKING));
        // Back releases the review and its claim.
        wizard.key("Escape");
        assert_eq!(wizard.execute, None);
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!(wizard.plan, None);
        assert_eq!(wizard.withdraw, Some(*plan.nonce()));
        assert_eq!(wizard.wanted(), Some(Asked::Withdraw));
        wizard.withdraw = None;
        wizard.asked = Some(Asked::Withdraw);
        wizard.answered(Ok(Answer::Withdrawn));
        assert_eq!((&wizard.page, wizard.wanted()), (&Page::Settings, None));
    }

    #[test]
    fn a_refused_proposal_is_said_on_settings() {
        let mut wizard = filled();
        wizard.key("Return");
        wizard.proposal = None;
        wizard.sent(Asked::Review);
        // Typing while the service reviews keeps saying so.
        wizard.key("Up");
        assert_eq!(wizard.notice, Some(REVIEWING));
        wizard.answered(Ok(Answer::Refused("the selected disk changed")));
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!(wizard.notice, Some("the selected disk changed"));
        assert!(!wizard.reviewing());
        // It can be proposed again.
        wizard.key("Down");
        wizard.key("Return");
        assert_eq!(wizard.wanted(), Some(Asked::Review));
    }

    #[test]
    fn a_review_no_longer_wanted_is_released() {
        // Left before it was sent: never sent.
        let mut wizard = filled();
        wizard.key("Return");
        wizard.key("Escape");
        assert_eq!(wizard.page, Page::Destinations);
        assert!(wizard.proposal.is_none());
        assert_eq!(wizard.wanted(), None);
        // Left while the service reviewed: released when it comes, even
        // after settings are shown again.
        let mut wizard = filled();
        wizard.key("Return");
        let plan = reviewed(&wizard);
        wizard.proposal = None;
        wizard.sent(Asked::Review);
        wizard.key("Escape");
        wizard.key("Return");
        assert_eq!(wizard.page, Page::Settings);
        wizard.answered(Ok(Answer::Reviewed(plan.clone())));
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!(wizard.plan, None);
        assert_eq!(wizard.withdraw, Some(*plan.nonce()));
        // The release goes before anything the page wants.
        wizard.catalog = Catalog::Unasked;
        assert_eq!(wizard.wanted(), Some(Asked::Withdraw));
        // A lost service takes the review, and its claim, with it.
        let mut wizard = filled();
        wizard.key("Return");
        let plan = reviewed(&wizard);
        wizard.proposal = None;
        wizard.sent(Asked::Review);
        wizard.answered(Ok(Answer::Reviewed(plan)));
        wizard.answered(Err("the installer service connection ended".into()));
        assert_eq!(wizard.page, Page::Unavailable);
        assert_eq!((wizard.plan.is_none(), wizard.withdraw), (true, None));
        assert_eq!(wizard.draft.values(), ["al", "h", "us", "Etc/UTC"]);
    }

    #[test]
    fn a_review_given_up_never_answers_a_later_proposal() {
        let mut wizard = filled();
        wizard.key("Return");
        let first = reviewed(&wizard);
        wizard.proposal = None;
        wizard.sent(Asked::Review);
        // Leave, choose the other disk, and propose again at once.
        for chord in ["Escape", "Up", "Return", "Return"] {
            wizard.key(chord);
        }
        assert_eq!(wizard.notice, Some(REVIEWING));
        let (disk, _) = wizard.proposal.clone().unwrap();
        assert_eq!(disk, wizard.disks.first().unwrap().disk);
        assert_eq!(wizard.wanted(), None);
        // The first review is released, not shown, and the second
        // proposal goes after the release.
        wizard.answered(Ok(Answer::Reviewed(first.clone())));
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!(wizard.withdraw, Some(*first.nonce()));
        assert_eq!(wizard.wanted(), Some(Asked::Withdraw));
        wizard.withdraw = None;
        wizard.sent(Asked::Withdraw);
        wizard.answered(Ok(Answer::Withdrawn));
        assert_eq!(wizard.wanted(), Some(Asked::Review));
        let second = reviewed(&wizard);
        wizard.proposal = None;
        wizard.sent(Asked::Review);
        wizard.answered(Ok(Answer::Reviewed(second.clone())));
        assert_eq!(wizard.page, Page::Review);
        assert_eq!(wizard.plan, Some(second));
        // A refusal of a review given up is not said of a later proposal.
        let mut wizard = filled();
        wizard.key("Return");
        wizard.proposal = None;
        wizard.sent(Asked::Review);
        for chord in ["Escape", "Return", "Return"] {
            wizard.key(chord);
        }
        wizard.answered(Ok(Answer::Refused("the selected disk changed")));
        assert_eq!(wizard.notice, Some(REVIEWING));
        assert_eq!(wizard.wanted(), Some(Asked::Review));
    }

    /// A wizard showing the service's review of `filled`.
    fn on_review() -> Wizard {
        let mut wizard = filled();
        wizard.key("Return");
        let plan = reviewed(&wizard);
        wizard.proposal = None;
        wizard.sent(Asked::Review);
        wizard.answered(Ok(Answer::Reviewed(plan)));
        assert_eq!(wizard.page, Page::Review);
        wizard
    }

    /// Where the probes allow both storages, u on the review withdraws it
    /// and proposes the same disk and drafts unencrypted, and e on that
    /// review goes back; where they do not, or once Return has asked to
    /// install, neither does anything.
    #[test]
    fn the_review_offers_the_other_storage_where_the_probes_allow() {
        let mut wizard = on_review();
        for chord in ["u", "e"] {
            wizard.key(chord);
            assert_eq!((&wizard.page, wizard.wanted()), (&Page::Review, None));
        }
        assert!(!wizard.unencrypted);
        let mut wizard = filled();
        wizard.key("Return");
        let (disk, settings) = wizard.proposal.take().unwrap();
        wizard.sent(Asked::Review);
        let bound = crate::service::tests::bound_plan(&disk, &settings);
        wizard.answered(Ok(Answer::Reviewed(Box::new(bound.clone()))));
        assert!(wizard.state().ends_with(" disclosure=device-bound"));
        wizard.key("e");
        assert_eq!((&wizard.page, wizard.wanted()), (&Page::Review, None));
        // Shift or Caps Lock sends the capital the page names.
        wizard.key("U");
        assert!(wizard.unencrypted);
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!(wizard.withdraw, Some(*bound.nonce()));
        assert_eq!(wizard.proposal, Some((disk.clone(), settings.clone())));
        // The review is released before the new proposal is sent.
        assert_eq!(wizard.wanted(), Some(Asked::Withdraw));
        wizard.withdraw = None;
        wizard.withdrawing = Some(*bound.nonce());
        wizard.sent(Asked::Withdraw);
        wizard.answered(Ok(Answer::Withdrawn));
        assert_eq!(wizard.wanted(), Some(Asked::Review));
        wizard.proposal = None;
        wizard.sent(Asked::Review);
        let chosen = bound.clone().unencrypted();
        wizard.answered(Ok(Answer::Reviewed(Box::new(chosen.clone()))));
        assert_eq!(wizard.page, Page::Review);
        assert!(wizard
            .state()
            .ends_with(" storage=unencrypted tpm=found console=found disclosure=chosen"));
        // The choice stands for the next proposal until e takes it back.
        wizard.key("u");
        assert_eq!((&wizard.page, wizard.wanted()), (&Page::Review, None));
        wizard.key("e");
        assert!(!wizard.unencrypted);
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!(wizard.withdraw, Some(*chosen.nonce()));
        // Once Return asked to install, the review is what installs.
        let mut wizard = filled();
        wizard.key("Return");
        let (disk, settings) = wizard.proposal.take().unwrap();
        wizard.sent(Asked::Review);
        let bound = crate::service::tests::bound_plan(&disk, &settings);
        wizard.answered(Ok(Answer::Reviewed(Box::new(bound))));
        wizard.key("Return");
        wizard.key("u");
        assert_eq!(wizard.page, Page::Review);
        assert!(!wizard.unencrypted && wizard.withdraw.is_none());
    }

    /// Sends the queued execute, as the front end does.
    fn send_execute(wizard: &mut Wizard) -> [u8; 32] {
        let plan = wizard.execute.take().unwrap();
        wizard.executing = Some(*plan.nonce());
        wizard.sent(Asked::Execute);
        *plan.nonce()
    }

    fn state(nonce: [u8; 32], stage: Stage) -> Answer {
        Answer::Standing(Standing::Review { nonce, stage })
    }

    /// Asks for and takes one state, as polling does.
    fn polled(wizard: &mut Wizard, answer: Answer) {
        wizard.poll_due = true;
        assert_eq!(wizard.wanted(), Some(Asked::Status));
        wizard.sent(Asked::Status);
        wizard.answered(Ok(answer));
    }

    #[test]
    fn an_executed_review_is_followed_from_consent_to_completion() {
        let mut wizard = on_review();
        wizard.key("Return");
        // A second Enter asks nothing more.
        wizard.key("Return");
        let nonce = send_execute(&mut wizard);
        wizard.key("Return");
        assert_eq!(wizard.execute, None);
        wizard.answered(Ok(state(nonce, Stage::AwaitingConsent)));
        assert_eq!(wizard.page, Page::Progress(Progress::Consent));
        // Only a due poll asks.
        assert_eq!(wizard.wanted(), None);
        polled(&mut wizard, state(nonce, Stage::AwaitingConsent));
        assert_eq!(wizard.page, Page::Progress(Progress::Consent));
        let running = Stage::Running(crate::outcome::Phase::WritingFilesystems);
        polled(&mut wizard, state(nonce, running));
        assert_eq!(
            wizard.page,
            Page::Progress(Progress::Running(crate::outcome::Phase::WritingFilesystems))
        );
        // Nothing a key does stops or leaves a running installation.
        for chord in ["Escape", "Return", "PageUp"] {
            wizard.key(chord);
        }
        assert_eq!((wizard.withdraw, wizard.executing), (None, Some(nonce)));
        polled(&mut wizard, state(nonce, Stage::Complete));
        assert_eq!(wizard.page, Page::Complete);
        assert_eq!((wizard.executing, wizard.plan.is_none()), (None, true));
        wizard.poll_due = true;
        assert_eq!(wizard.wanted(), None);
        // A completion reported stands when the service goes.
        wizard.answered(Err("the installer service connection ended".into()));
        assert_eq!(wizard.page, Page::Complete);
    }

    /// Return on completion asks, once, for the chosen ending of the
    /// review that completed, restart by default; a refusal is shown and
    /// Return asks again, and an accepted ending takes no more keys.
    #[test]
    fn a_complete_installation_restarts_or_powers_off_on_return() {
        let mut wizard = on_review();
        wizard.key("Return");
        let nonce = send_execute(&mut wizard);
        wizard.answered(Ok(state(nonce, Stage::Complete)));
        assert_eq!(wizard.page, Page::Complete);
        assert_eq!(wizard.completed, Some(nonce));
        assert_eq!(wizard.state(), "page=complete choice=restart end=offered");
        assert_eq!(
            wizard.key_sections().first().map(|s| s.title),
            Some("Complete")
        );
        for chord in ["Escape", "PageUp", "a"] {
            wizard.key(chord);
        }
        assert_eq!(wizard.wanted(), None);
        // Arrows choose a button, the same one again stays put, and Tab
        // and S-Tab move to the other.
        for (chord, choice) in [
            ("Up", "restart"),
            ("Left", "restart"),
            ("Down", "poweroff"),
            ("Right", "poweroff"),
            ("Down", "poweroff"),
            ("Tab", "restart"),
            ("S-Tab", "poweroff"),
            ("Left", "restart"),
            ("Right", "poweroff"),
        ] {
            wizard.key(chord);
            assert_eq!(
                wizard.state(),
                format!("page=complete choice={choice} end=offered")
            );
        }
        wizard.key("Return");
        assert_eq!(wizard.wanted(), Some(Asked::End));
        assert_eq!(wizard.power, Power::Wanted(Ending::PowerOff));
        wizard.power = Power::Sent(Ending::PowerOff);
        wizard.sent(Asked::End);
        assert_eq!(
            wizard.state(),
            "page=complete choice=poweroff end=asked-poweroff"
        );
        // A request in flight takes no other key.
        for chord in ["Return", "Up"] {
            wizard.key(chord);
        }
        assert_eq!(wizard.wanted(), None);
        assert_eq!(wizard.power, Power::Sent(Ending::PowerOff));
        let refused = "the computer could not be restarted or powered off";
        wizard.answered(Ok(Answer::Refused(refused)));
        assert_eq!(wizard.power, Power::Refused(refused));
        assert_eq!(wizard.state(), "page=complete choice=poweroff end=refused");
        // After a refusal the other ending may be chosen.
        wizard.key("Left");
        wizard.key("Return");
        assert_eq!(wizard.power, Power::Wanted(Ending::Restart));
        wizard.power = Power::Sent(Ending::Restart);
        wizard.sent(Asked::End);
        wizard.answered(Ok(Answer::Ending(Ending::Restart)));
        assert_eq!(
            wizard.state(),
            "page=complete choice=restart end=accepted-restart"
        );
        for chord in ["Return", "Down"] {
            wizard.key(chord);
        }
        assert_eq!(wizard.wanted(), None);
        assert_eq!(wizard.choice, Ending::Restart);
        assert!(wizard.key_sections().first().map(|s| s.title) != Some("Complete"));
        // The session ends with the connection; the page stands.
        wizard.lost();
        assert_eq!(wizard.page, Page::Complete);
        assert_eq!(wizard.power, Power::Accepted(Ending::Restart));
        // A connection lost before the answer, or before Return, leaves
        // nothing to ask: the page says to end the session by other means.
        for (choice, before, after, end) in [
            (
                Ending::Restart,
                Power::Offered,
                Power::Unavailable,
                "unavailable",
            ),
            (
                Ending::PowerOff,
                Power::Refused("no"),
                Power::Unavailable,
                "unavailable",
            ),
            (
                Ending::PowerOff,
                Power::Sent(Ending::PowerOff),
                Power::Unknown(Ending::PowerOff),
                "unknown-poweroff",
            ),
        ] {
            wizard.choice = choice;
            wizard.power = before;
            wizard.lost();
            assert_eq!(wizard.page, Page::Complete);
            assert_eq!(wizard.power, after);
            assert_eq!(
                wizard.state(),
                format!("page=complete choice={} end={end}", ending_name(choice))
            );
            wizard.key("Return");
            assert_eq!(wizard.wanted(), None);
        }
    }

    #[test]
    fn only_the_executed_review_reports_its_outcome() {
        type Report = fn([u8; 32]) -> Answer;
        let cases: [(Report, Page); 4] = [
            (
                |nonce| state(nonce, Stage::Failed(crate::outcome::Failure::WriteFailed)),
                Page::Progress(Progress::Failed(crate::outcome::Failure::WriteFailed)),
            ),
            (
                |_| Answer::Standing(Standing::Idle),
                Page::Progress(Progress::Unknown),
            ),
            (
                |_| state([5; 32], Stage::Complete),
                Page::Progress(Progress::Unknown),
            ),
            (
                |nonce| state(nonce, Stage::Reviewed),
                Page::Progress(Progress::Unknown),
            ),
        ];
        for (answer, page) in cases {
            let mut wizard = on_review();
            wizard.key("Return");
            let nonce = send_execute(&mut wizard);
            wizard.answered(Ok(state(nonce, Stage::AwaitingConsent)));
            polled(&mut wizard, answer(nonce));
            assert_eq!(wizard.page, page);
            assert_eq!(wizard.executing, None);
            wizard.poll_due = true;
            assert_eq!(wizard.wanted(), None);
        }
        // Declined at the prompt: the claim is released and settings say
        // why, ready for a new review.
        let mut wizard = on_review();
        wizard.key("Return");
        let nonce = send_execute(&mut wizard);
        wizard.answered(Ok(state(nonce, Stage::AwaitingConsent)));
        polled(&mut wizard, state(nonce, Stage::Abandoned("declined")));
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!(wizard.notice, Some("declined"));
        assert_eq!((wizard.plan.is_none(), wizard.executing), (true, None));
        wizard.key("Return");
        assert_eq!(wizard.wanted(), Some(Asked::Review));
    }

    #[test]
    fn an_execute_refused_or_abandoned_at_once_is_said() {
        let mut wizard = on_review();
        wizard.key("Return");
        send_execute(&mut wizard);
        wizard.answered(Ok(Answer::Refused("trusted consent is unavailable")));
        assert_eq!(wizard.page, Page::Review);
        assert_eq!(wizard.review_notice, Some("trusted consent is unavailable"));
        assert_eq!(wizard.executing, None);
        // The review is still held: it may be executed again or left.
        wizard.key("Return");
        assert_eq!(wizard.wanted(), Some(Asked::Execute));
        // The recheck found the disk changed: the claim is released.
        let mut wizard = on_review();
        wizard.key("Return");
        let nonce = send_execute(&mut wizard);
        wizard.answered(Ok(state(
            nonce,
            Stage::Abandoned("the selected disk changed"),
        )));
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!(wizard.notice, Some("the selected disk changed"));
        assert_eq!(wizard.withdraw, None);
        // Left while execute was with the service: the release follows,
        // unless the execute already ended the review.
        let mut wizard = on_review();
        wizard.key("Return");
        let nonce = send_execute(&mut wizard);
        wizard.key("Escape");
        assert_eq!(wizard.withdraw, Some(nonce));
        wizard.answered(Ok(state(nonce, Stage::AwaitingConsent)));
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!(wizard.wanted(), Some(Asked::Withdraw));
        let mut wizard = on_review();
        wizard.key("Return");
        let nonce = send_execute(&mut wizard);
        wizard.key("Escape");
        wizard.answered(Ok(state(
            nonce,
            Stage::Abandoned("the selected disk changed"),
        )));
        assert_eq!((wizard.withdraw, wizard.executing), (None, None));
        assert_eq!(wizard.page, Page::Settings);
    }

    #[test]
    fn leaving_the_prompt_withdraws_and_keeps_the_outcome_until_released() {
        let mut wizard = on_review();
        wizard.key("Return");
        let nonce = send_execute(&mut wizard);
        wizard.answered(Ok(state(nonce, Stage::AwaitingConsent)));
        // A state already asked for when the prompt is left.
        wizard.poll_due = true;
        wizard.sent(Asked::Status);
        wizard.key("Escape");
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!(wizard.withdraw, Some(nonce));
        wizard.answered(Ok(state(nonce, Stage::AwaitingConsent)));
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!(wizard.wanted(), Some(Asked::Withdraw));
        // Consent given meanwhile: the release fails and the connection
        // ends, so the outcome is unknown, not merely unavailable.
        let mut lost = Wizard {
            asked: None,
            ..on_review()
        };
        lost.key("Return");
        let nonce = send_execute(&mut lost);
        lost.answered(Ok(state(nonce, Stage::AwaitingConsent)));
        lost.key("Escape");
        lost.withdraw = None;
        lost.sent(Asked::Withdraw);
        lost.answered(Err(
            "the installer service did not release the review".into()
        ));
        assert_eq!(lost.page, Page::Progress(Progress::Unknown));
        // Released: the outcome is settled.
        wizard.withdrawing = wizard.withdraw.take();
        wizard.sent(Asked::Withdraw);
        wizard.answered(Ok(Answer::Withdrawn));
        assert_eq!(wizard.executing, None);
        wizard.answered(Err("the installer service connection ended".into()));
        assert_eq!(wizard.page, Page::Unavailable);
    }

    #[test]
    fn abandoning_a_connection_with_an_execute_unsettled_is_unknown() {
        // Escape at the prompt, back to welcome and on to the disk wait
        // while the release is still out; leaving that wait drops the
        // connection, and consent may have won.
        let mut wizard = on_review();
        wizard.key("Return");
        let nonce = send_execute(&mut wizard);
        wizard.answered(Ok(state(nonce, Stage::AwaitingConsent)));
        wizard.key("Escape");
        wizard.withdrawing = wizard.withdraw.take();
        wizard.sent(Asked::Withdraw);
        for chord in ["Escape", "Escape", "Return"] {
            wizard.key(chord);
        }
        assert_eq!(wizard.page, Page::Waiting);
        assert_eq!(wizard.key("Escape"), Action::Abandon);
        assert_eq!(wizard.page, Page::Progress(Progress::Unknown));
        assert_eq!(wizard.executing, None);
        // Without an execute out, leaving the wait is just leaving.
        let mut wizard = listed();
        wizard.key("Escape");
        wizard.key("Return");
        assert_eq!(wizard.key("Escape"), Action::Abandon);
        assert_eq!(wizard.page, Page::Welcome);
    }

    #[test]
    fn a_reported_failure_stands_when_the_service_goes() {
        let mut wizard = on_review();
        wizard.key("Return");
        let nonce = send_execute(&mut wizard);
        wizard.answered(Ok(state(nonce, Stage::AwaitingConsent)));
        let failed = crate::outcome::Failure::VerificationFailed;
        polled(&mut wizard, state(nonce, Stage::Failed(failed)));
        wizard.answered(Err("the installer service connection ended".into()));
        assert_eq!(wizard.page, Page::Progress(Progress::Failed(failed)));
    }

    #[test]
    fn an_execute_for_a_review_not_held_returns_to_settings() {
        let mut wizard = on_review();
        wizard.key("Return");
        send_execute(&mut wizard);
        wizard.answered(Ok(Answer::Unheld("the review is out of date")));
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!(wizard.notice, Some("the review is out of date"));
        assert_eq!((wizard.plan.is_none(), wizard.executing), (true, None));
        // Left meanwhile: there is no review to release either.
        let mut wizard = on_review();
        wizard.key("Return");
        send_execute(&mut wizard);
        wizard.key("Escape");
        assert!(wizard.withdraw.is_some());
        wizard.answered(Ok(Answer::Unheld("there is no review")));
        assert_eq!((wizard.withdraw, wizard.executing), (None, None));
        // Another review held: the one shown is released, so a claim
        // cannot outlive what the window shows.
        let mut wizard = on_review();
        wizard.key("Return");
        let nonce = send_execute(&mut wizard);
        wizard.answered(Ok(Answer::Stale("the review is out of date")));
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!((wizard.withdraw, wizard.executing), (Some(nonce), None));
        assert_eq!(wizard.wanted(), Some(Asked::Withdraw));
    }

    #[test]
    fn an_end_reported_after_the_prompt_was_left_settles_it() {
        // Declined or expired as the prompt was left: nothing to release.
        let mut wizard = on_review();
        wizard.key("Return");
        let nonce = send_execute(&mut wizard);
        wizard.answered(Ok(state(nonce, Stage::AwaitingConsent)));
        wizard.poll_due = true;
        wizard.sent(Asked::Status);
        wizard.key("Escape");
        wizard.answered(Ok(state(nonce, Stage::Abandoned("declined"))));
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!((wizard.withdraw, wizard.executing), (None, None));
        assert_eq!(wizard.wanted(), None);
        // Consent won and the installation ended: its outcome is shown.
        let mut wizard = on_review();
        wizard.key("Return");
        let nonce = send_execute(&mut wizard);
        wizard.answered(Ok(state(nonce, Stage::AwaitingConsent)));
        wizard.poll_due = true;
        wizard.sent(Asked::Status);
        wizard.key("Escape");
        wizard.answered(Ok(state(nonce, Stage::Complete)));
        assert_eq!(wizard.page, Page::Complete);
        assert_eq!((wizard.withdraw, wizard.executing), (None, None));
    }

    #[test]
    fn a_service_lost_after_execute_leaves_the_outcome_unknown() {
        let mut wizard = on_review();
        wizard.key("Return");
        send_execute(&mut wizard);
        wizard.answered(Err("the installer service connection ended".into()));
        assert_eq!(wizard.page, Page::Progress(Progress::Unknown));
        assert_eq!(wizard.executing, None);
    }

    #[test]
    fn a_refused_catalog_is_said_and_asked_again_on_return() {
        let mut wizard = listed();
        wizard.key("Down");
        wizard.key("Return");
        wizard.asked = wizard.wanted();
        wizard.answered(Ok(Answer::Refused("the time zones could not be read")));
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!(wizard.wanted(), None);
        assert_eq!(wizard.zone_hint(), Some("the time zones could not be read"));
        assert_eq!(wizard.draft.values()[3], "");
        wizard.key("Escape");
        wizard.key("Return");
        assert_eq!(wizard.wanted(), Some(Asked::Zones));
    }

    #[test]
    fn an_absent_intake_shows_the_service_unavailable_at_once() {
        let mut front = Front::new();
        front.key("Return", Path::new("/nonexistent/td-setup/setup"));
        assert_eq!(front.wizard.page, Page::Unavailable);
        assert!(front.service.is_none());
        front.key("Escape", Path::new("/nonexistent/td-setup/setup"));
        assert_eq!(front.wizard.page, Page::Welcome);
    }

    #[test]
    fn the_window_lists_the_service_disks_and_asks_again_on_return() {
        let intake = intake("front-list", usize::MAX, listing);
        let mut front = Front::new();
        front.key("Return", &intake);
        assert_eq!(front.wizard.page, Page::Waiting);
        settle(&mut front, Page::Destinations);
        assert_eq!(front.wizard.disks, [crate::service::tests::listed()]);
        // Escape keeps the connection; Enter asks it again.
        front.key("Escape", &intake);
        assert!(front.service.is_some());
        front.key("Return", &intake);
        assert!(front.service.as_ref().unwrap().pending());
        settle(&mut front, Page::Destinations);
        // A chosen disk's settings ask the same connection for time zones.
        front.key("Down", &intake);
        front.key("Return", &intake);
        assert_eq!(front.wizard.page, Page::Settings);
        assert_eq!(front.wizard.asked, Some(Asked::Zones));
        let deadline = Instant::now() + Duration::from_secs(20);
        while front.wizard.catalog != Catalog::Listed {
            assert!(Instant::now() < deadline);
            front.receive();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(front.wizard.draft.values()[3], "Etc/UTC");
        assert_eq!(front.wizard.asked, None);
    }

    #[test]
    fn the_window_shows_the_service_review_and_withdraws_it_on_escape() {
        let intake = intake("front-review", usize::MAX, listing);
        let mut front = Front::new();
        front.key("Return", &intake);
        settle(&mut front, Page::Destinations);
        front.key("Down", &intake);
        front.key("Return", &intake);
        let deadline = Instant::now() + Duration::from_secs(20);
        while front.wizard.catalog != Catalog::Listed {
            assert!(Instant::now() < deadline);
            front.receive();
            std::thread::sleep(Duration::from_millis(1));
        }
        for chord in ["a", "l", "Tab", "h", "Tab", "Tab", "Return"] {
            front.key(chord, &intake);
        }
        assert_eq!(front.wizard.asked, Some(Asked::Review));
        settle(&mut front, Page::Review);
        let plan = front.wizard.plan.clone().unwrap();
        assert_eq!(plan.destination(), &crate::service::tests::disk());
        assert_eq!(plan.settings().username(), "al");
        front.key("Escape", &intake);
        assert_eq!(front.wizard.page, Page::Settings);
        assert_eq!(front.wizard.asked, Some(Asked::Withdraw));
        let deadline = Instant::now() + Duration::from_secs(20);
        while front.wizard.asked.is_some() {
            assert!(Instant::now() < deadline);
            front.receive();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(front.service.is_some());
        assert_eq!(front.wizard.page, Page::Settings);
    }

    #[test]
    fn a_review_proposed_again_at_once_follows_the_release_of_the_last() {
        // This service is busy while it holds a review, as the core is.
        let intake = intake("front-hold", usize::MAX, holding());
        let mut front = Front::new();
        front.key("Return", &intake);
        settle(&mut front, Page::Destinations);
        front.key("Down", &intake);
        front.key("Return", &intake);
        let deadline = Instant::now() + Duration::from_secs(20);
        while front.wizard.catalog != Catalog::Listed {
            assert!(Instant::now() < deadline);
            front.receive();
            std::thread::sleep(Duration::from_millis(1));
        }
        for chord in ["a", "l", "Tab", "h", "Tab", "Tab", "Return"] {
            front.key(chord, &intake);
        }
        settle(&mut front, Page::Review);
        // Back and straight on again: the release must go first.
        front.key("Escape", &intake);
        front.key("Return", &intake);
        settle(&mut front, Page::Review);
        assert_eq!(front.wizard.notice, None);
    }

    #[test]
    fn the_window_follows_an_installation_to_its_completion() {
        let intake = intake("front-install", usize::MAX, installing());
        let mut front = Front::new();
        front.key("Return", &intake);
        settle(&mut front, Page::Destinations);
        front.key("Down", &intake);
        front.key("Return", &intake);
        let deadline = Instant::now() + Duration::from_secs(20);
        while front.wizard.catalog != Catalog::Listed {
            assert!(Instant::now() < deadline);
            front.receive();
            std::thread::sleep(Duration::from_millis(1));
        }
        for chord in ["a", "l", "Tab", "h", "Tab", "Tab", "Return"] {
            front.key(chord, &intake);
        }
        settle(&mut front, Page::Review);
        front.key("Return", &intake);
        // The turn loop's clock drives polling.
        let mut now = 0;
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut seen = Vec::new();
        while front.wizard.page != Page::Complete {
            assert!(Instant::now() < deadline, "{seen:?}");
            front.receive();
            if seen.last() != Some(&front.wizard.page) {
                seen.push(front.wizard.page.clone());
            }
            if front.wizard.executing.is_some() {
                front.poll(now);
            }
            now += POLL;
            std::thread::sleep(Duration::from_millis(1));
        }
        // The execute may be answered before the first look.
        seen.retain(|page| *page != Page::Review);
        assert_eq!(
            seen,
            [
                Page::Progress(Progress::Consent),
                Page::Progress(Progress::Running(crate::outcome::Phase::PreparingDisk)),
                Page::Complete,
            ]
        );
        // Return restarts the installation that completed, on the same
        // connection.
        front.key("Return", &intake);
        let deadline = Instant::now() + Duration::from_secs(20);
        while front.wizard.power != Power::Accepted(Ending::Restart) {
            assert!(Instant::now() < deadline, "{:?}", front.wizard.power);
            front.receive();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(front.wizard.completed, Some([7; 32]));
    }

    /// A front end at the consent view of an `installing` service.
    fn at_consent(name: &str) -> (Front, PathBuf) {
        let intake = intake(name, usize::MAX, installing());
        let mut front = Front::new();
        front.key("Return", &intake);
        settle(&mut front, Page::Destinations);
        front.key("Down", &intake);
        front.key("Return", &intake);
        let deadline = Instant::now() + Duration::from_secs(20);
        while front.wizard.catalog != Catalog::Listed {
            assert!(Instant::now() < deadline);
            front.receive();
            std::thread::sleep(Duration::from_millis(1));
        }
        for chord in ["a", "l", "Tab", "h", "Tab", "Tab", "Return"] {
            front.key(chord, &intake);
        }
        settle(&mut front, Page::Review);
        front.key("Return", &intake);
        settle(&mut front, Page::Progress(Progress::Consent));
        (front, intake)
    }

    /// Takes the outstanding answer.
    fn answer_taken(front: &mut Front) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while front.wizard.asked.is_some() {
            assert!(Instant::now() < deadline);
            front.receive();
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn status_is_asked_at_most_every_poll_interval_from_each_ask() {
        let (mut front, _intake) = at_consent("front-poll");
        front.poll(10_000);
        assert_eq!(front.wizard.asked, Some(Asked::Status));
        answer_taken(&mut front);
        // Answered at once: the next ask still waits out the interval.
        front.poll(10_000 + POLL - 1);
        assert_eq!(front.wizard.asked, None);
        front.poll(10_000 + POLL);
        assert_eq!(front.wizard.asked, Some(Asked::Status));
    }

    #[test]
    fn the_window_withdraws_at_the_prompt_over_its_connection() {
        let (mut front, intake) = at_consent("front-consent");
        front.key("Escape", &intake);
        assert_eq!(front.wizard.page, Page::Settings);
        assert_eq!(front.wizard.asked, Some(Asked::Withdraw));
        answer_taken(&mut front);
        assert_eq!(front.wizard.executing, None);
        assert!(front.service.is_some());
        assert_eq!(front.wizard.page, Page::Settings);
    }

    #[test]
    fn disks_asked_while_the_catalog_is_awaited_are_asked_after_it() {
        let intake = intake("front-queue", usize::MAX, slow_catalog);
        let mut front = Front::new();
        front.key("Return", &intake);
        settle(&mut front, Page::Destinations);
        front.key("Down", &intake);
        front.key("Return", &intake);
        assert_eq!(front.wizard.asked, Some(Asked::Zones));
        front.key("Escape", &intake);
        front.key("Escape", &intake);
        front.key("Return", &intake);
        // Waiting on disks while the catalog is still outstanding: the
        // disks are asked once it arrives, on the same connection.
        assert_eq!(front.wizard.page, Page::Waiting);
        assert_eq!(front.wizard.asked, Some(Asked::Zones));
        settle(&mut front, Page::Destinations);
        assert_eq!(front.wizard.catalog, Catalog::Listed);
        assert_eq!(front.wizard.asked, None);
    }

    #[test]
    fn leaving_a_silent_service_abandons_its_connection() {
        let intake = intake("front-silent", usize::MAX, silent);
        let mut front = Front::new();
        front.key("Return", &intake);
        assert!(front.service.as_ref().unwrap().pending());
        front.key("Escape", &intake);
        assert_eq!(front.wizard.page, Page::Welcome);
        assert!(front.service.is_none());
    }

    #[test]
    fn a_service_that_goes_while_listed_takes_its_disks() {
        let intake = intake("front-gone", 1, listing);
        let mut front = Front::new();
        front.key("Return", &intake);
        settle(&mut front, Page::Destinations);
        front.key("Down", &intake);
        // The fake closes after one reply; the idle worker notices.
        settle(&mut front, Page::Unavailable);
        assert!(front.wizard.disks.is_empty());
        assert!(front.service.is_none());
    }

    fn titles(wizard: &Wizard) -> Vec<&'static str> {
        wizard
            .key_sections()
            .iter()
            .map(|section| section.title)
            .collect()
    }

    #[test]
    #[allow(clippy::indexing_slicing)]
    fn the_key_list_leads_with_the_shown_page_and_derives_the_form() {
        let mut wizard = Wizard::new();
        let order = [
            "Welcome",
            "Disks",
            "Settings",
            "Time zone",
            "Review",
            "Consent",
            "Complete",
            "Recovery key",
            "Keep the key",
        ];
        assert_eq!(titles(&wizard), order);
        let sections = wizard.key_sections();
        assert_eq!(
            sections[0].rows,
            [
                keys::row(("Return", "new installation: erase the selected disk")),
                keys::row(("r", "reinstall an existing system and keep personal files"))
            ]
        );
        // The form's rows are the drafts' own tables, after the wizard's.
        let settings = &sections[2];
        assert_eq!(settings.rows[0].keys, "Escape");
        let fields: Vec<_> = crate::settings::FIELD_KEYS
            .iter()
            .copied()
            .map(keys::row)
            .collect();
        assert_eq!(settings.rows[1..], fields[..]);
        let zone = &sections[3];
        assert_eq!(zone.rows[0].keys, "Return");
        let zones: Vec<_> = crate::settings::ZONE_KEYS
            .iter()
            .copied()
            .map(keys::row)
            .collect();
        assert_eq!(zone.rows[2..], zones[..]);

        wizard.key("Return");
        assert_eq!(titles(&wizard)[..2], ["Disks", "Welcome"]);
        let mut wizard = listed();
        assert_eq!(titles(&wizard)[..2], ["Disks", "Welcome"]);
        assert!(wizard.key_sections()[0]
            .rows
            .contains(&keys::row(("Up/Down", "select the disk above or below"))));
        wizard.key("Down");
        wizard.key("Return");
        assert_eq!(wizard.page, Page::Settings);
        assert_eq!(titles(&wizard)[..3], ["Settings", "Welcome", "Disks"]);
        let mut wizard = filled();
        assert_eq!(wizard.draft.focused(), TIME_ZONE);
        assert_eq!(
            titles(&wizard),
            [
                "Time zone",
                "Settings",
                "Welcome",
                "Disks",
                "Review",
                "Consent",
                "Complete",
                "Recovery key",
                "Keep the key"
            ]
        );
        // The open time zone list leads with its own keys, then the
        // form's; the layout's list leads with the form's, which name it.
        wizard.key(" ");
        assert!(wizard.draft.is_open());
        assert_eq!(
            titles(&wizard)[..3],
            ["Time zone list", "Time zone", "Settings"]
        );
        assert_eq!(titles(&wizard).len(), 10);
        wizard.key("Tab");
        wizard.key("S-Tab");
        wizard.key("S-Tab");
        wizard.key(" ");
        assert!(wizard.draft.is_open());
        assert_eq!(titles(&wizard)[0], "Settings");
        assert_eq!(titles(&wizard).len(), 9);
        let mut wizard = on_review();
        assert_eq!(titles(&wizard)[0], "Review");
        wizard.key("Return");
        send_execute(&mut wizard);
        wizard.follow(Standing::Review {
            nonce: wizard.executing.unwrap(),
            stage: Stage::AwaitingConsent,
        });
        assert_eq!(wizard.page, Page::Progress(Progress::Consent));
        assert_eq!(titles(&wizard)[0], "Consent");
        wizard.page = Page::Complete;
        assert_eq!(titles(&wizard)[0], "Welcome");
        wizard.completed = Some([1; 32]);
        assert_eq!(titles(&wizard)[0], "Complete");
        wizard.page = Page::Progress(Progress::Unknown);
        assert_eq!(titles(&wizard), order);
        // The recovery key's pages lead with their own; asking and
        // finishing take no key.
        wizard.page = Page::Recovery(KeyStep::Shown);
        assert_eq!(titles(&wizard)[0], "Recovery key");
        wizard.page = Page::Recovery(KeyStep::Kept);
        assert_eq!(titles(&wizard)[0], "Keep the key");
        // Once said kept, neither of its keys acts, so it is not listed.
        wizard.acknowledge = true;
        assert!(!titles(&wizard).contains(&"Keep the key"));
        wizard.acknowledge = false;
        for page in [
            Page::Recovery(KeyStep::Asking),
            Page::Progress(Progress::Finishing),
        ] {
            wizard.page = page;
            assert_eq!(titles(&wizard), order);
        }
    }

    #[test]
    fn every_page_key_list_is_spelled_as_the_keymap_spells_it() {
        let checked = |wizard: &Wizard| {
            let problems = keys::check(&wizard.key_sections());
            assert!(problems.is_empty(), "{:?}: {problems:#?}", wizard.page);
        };
        let mut wizard = Wizard::new();
        checked(&wizard);
        wizard.key("Return");
        checked(&wizard);
        let mut wizard = listed();
        checked(&wizard);
        wizard.key("Down");
        wizard.key("Return");
        assert_eq!(wizard.page, Page::Settings);
        checked(&wizard);
        let mut wizard = filled();
        assert_eq!(wizard.draft.focused(), TIME_ZONE);
        checked(&wizard);
        wizard.key(" ");
        assert!(wizard.draft.is_open());
        checked(&wizard);
        wizard.key("Escape");
        let mut wizard = on_review();
        checked(&wizard);
        wizard.key("Return");
        send_execute(&mut wizard);
        wizard.follow(Standing::Review {
            nonce: wizard.executing.unwrap(),
            stage: Stage::AwaitingConsent,
        });
        assert_eq!(wizard.page, Page::Progress(Progress::Consent));
        checked(&wizard);
        wizard.page = Page::Complete;
        checked(&wizard);
        for step in [KeyStep::Asking, KeyStep::Shown, KeyStep::Kept] {
            wizard.page = Page::Recovery(step);
            checked(&wizard);
        }
    }

    /// A wizard following `on_review`'s executed review into its recovery
    /// key's phase, where the key is to be asked for.
    fn at_key_phase() -> (Wizard, [u8; 32]) {
        let mut wizard = on_review();
        wizard.key("Return");
        let nonce = send_execute(&mut wizard);
        wizard.answered(Ok(state(nonce, Stage::AwaitingConsent)));
        let verifying = Stage::Running(crate::outcome::Phase::VerifyingBoot);
        polled(&mut wizard, state(nonce, verifying));
        polled(&mut wizard, state(nonce, Stage::Recovery));
        assert_eq!(wizard.page, Page::Recovery(KeyStep::Asking));
        (wizard, nonce)
    }

    /// As `at_key_phase`, with the key shown.
    fn key_shown() -> (Wizard, [u8; 32]) {
        let (mut wizard, nonce) = at_key_phase();
        assert_eq!(wizard.wanted(), Some(Asked::RecoveryKey));
        wizard.sent(Asked::RecoveryKey);
        wizard.answered(Ok(Answer::RecoveryKey(key(KEY))));
        assert_eq!(wizard.page, Page::Recovery(KeyStep::Shown));
        (wizard, nonce)
    }

    /// Sends the queued acknowledgement, as the front end does.
    fn send_acknowledge(wizard: &mut Wizard) {
        assert_eq!(wizard.wanted(), Some(Asked::Acknowledge));
        wizard.sent(Asked::Acknowledge);
    }

    #[test]
    fn the_recovery_key_is_asked_for_once_shown_and_acknowledged() {
        let (mut wizard, nonce) = at_key_phase();
        assert_eq!(wizard.state(), "page=recovery step=asking");
        // Nothing leaves the phase, and its state is not asked for.
        for chord in ["Escape", "Return", "0"] {
            wizard.key(chord);
        }
        assert_eq!(wizard.page, Page::Recovery(KeyStep::Asking));
        assert!(!wizard.following());
        assert_eq!(wizard.wanted(), Some(Asked::RecoveryKey));
        wizard.sent(Asked::RecoveryKey);
        wizard.poll_due = true;
        assert_eq!(wizard.wanted(), None);
        wizard.answered(Ok(Answer::RecoveryKey(key(KEY))));
        assert_eq!(wizard.page, Page::Recovery(KeyStep::Shown));
        let shown = wizard.recovery.as_ref().unwrap().display();
        assert_eq!(shown.as_str(), SHOWN);
        // No digit of it reaches the evidence.
        assert_eq!(wizard.state(), "page=recovery step=shown");
        // It was asked for once: the phase reported again asks nothing.
        wizard.follow(Standing::Review {
            nonce,
            stage: Stage::Recovery,
        });
        assert_eq!(wizard.page, Page::Recovery(KeyStep::Shown));
        assert_eq!(wizard.wanted(), None);
        // Return leads to the step that says it is not shown again, and
        // Escape back to it; digits and other keys do nothing, and none of
        // this sends.
        wizard.key("Return");
        assert_eq!(wizard.page, Page::Recovery(KeyStep::Kept));
        assert_eq!(wizard.state(), "page=recovery step=kept");
        assert_eq!(wizard.wanted(), None);
        wizard.key("Escape");
        assert_eq!(wizard.page, Page::Recovery(KeyStep::Shown));
        for chord in ["0", "s", "Tab", "space"] {
            wizard.key(chord);
            assert_eq!(wizard.page, Page::Recovery(KeyStep::Shown), "{chord}");
        }
        wizard.key("Return");
        assert_eq!(wizard.wanted(), None);
        // Return there says it was kept: the acknowledgement is sent once,
        // and the key can no longer be shown from here.
        wizard.key("Return");
        send_acknowledge(&mut wizard);
        for chord in ["Return", "Escape"] {
            wizard.key(chord);
            assert_eq!(wizard.page, Page::Recovery(KeyStep::Kept), "{chord}");
            assert_eq!(wizard.wanted(), None);
        }
        wizard.answered(Ok(Answer::Acknowledged));
        // Taken: the key is forgotten, and the installation finishes,
        // followed again; the phase reported still is finishing.
        assert_eq!(wizard.page, Page::Progress(Progress::Finishing));
        assert_eq!(wizard.state(), "page=finishing");
        assert!(wizard.recovery.is_none() && !wizard.acknowledge);
        assert!(wizard.following());
        polled(&mut wizard, state(nonce, Stage::Recovery));
        assert_eq!(wizard.page, Page::Progress(Progress::Finishing));
        assert!(wizard.recovery.is_none());
        polled(&mut wizard, state(nonce, Stage::Complete));
        assert_eq!(wizard.page, Page::Complete);
        assert_eq!(wizard.completed, Some(nonce));
        assert!(!wizard.acknowledged);
    }

    #[test]
    fn a_connection_lost_before_the_key_is_acknowledged_claims_no_withdrawal() {
        let lose = |wizard: &mut Wizard| {
            wizard.answered(Err("the installer service connection ended".into()));
        };
        let withdrawn = Page::Progress(Progress::Failed(Failure::RecoveryUnconfirmed));
        let unconfirmed = Page::Progress(Progress::Unconfirmed);
        // While asking for the key, showing it, on the step past it, or
        // with the acknowledgement queued but not sent: a running service
        // withdraws the installation, a stopped one did not, and nothing
        // says which.
        let (mut asking, _) = at_key_phase();
        asking.sent(Asked::RecoveryKey);
        let (shown, _) = key_shown();
        let (mut kept, _) = key_shown();
        kept.key("Return");
        let (mut queued, _) = key_shown();
        queued.key("Return");
        queued.key("Return");
        assert!(queued.acknowledge);
        for mut wizard in [asking, shown, kept, queued] {
            lose(&mut wizard);
            assert_eq!(wizard.page, unconfirmed);
            assert_eq!(wizard.state(), "page=unconfirmed");
            assert!(wizard.recovery.is_none() && !wizard.acknowledge);
            assert_eq!(wizard.executing, None);
            // It stands, and no key moves it.
            for chord in ["Return", "Escape"] {
                wizard.key(chord);
            }
            assert_eq!((&wizard.page, wizard.wanted()), (&unconfirmed, None));
            lose(&mut wizard);
            assert_eq!(wizard.page, unconfirmed);
        }
        // Once the acknowledgement is with the service, or taken, the
        // service may finish: the outcome is unknown.
        let (mut acknowledging, _) = key_shown();
        acknowledging.key("Return");
        acknowledging.key("Return");
        send_acknowledge(&mut acknowledging);
        let (mut acknowledged, _) = key_shown();
        acknowledged.key("Return");
        acknowledged.key("Return");
        send_acknowledge(&mut acknowledged);
        acknowledged.answered(Ok(Answer::Acknowledged));
        for mut wizard in [acknowledging, acknowledged] {
            lose(&mut wizard);
            assert_eq!(wizard.page, Page::Progress(Progress::Unknown));
            assert!(wizard.recovery.is_none());
        }
        // Only the service's own report of failure 6 says withdrawn, and
        // it stands when the service goes.
        let (mut wizard, nonce) = at_key_phase();
        wizard.follow(Standing::Review {
            nonce,
            stage: Stage::Failed(Failure::RecoveryUnconfirmed),
        });
        assert_eq!(wizard.page, withdrawn);
        assert_eq!(wizard.state(), "page=failed");
        lose(&mut wizard);
        assert_eq!(wizard.page, withdrawn);
        // Lost on a device-bound execution before the phase: an earlier
        // write or verification failure may still be its outcome.
        let mut wizard = on_review();
        wizard.key("Return");
        let nonce = send_execute(&mut wizard);
        wizard.answered(Ok(state(nonce, Stage::AwaitingConsent)));
        let verifying = Stage::Running(crate::outcome::Phase::VerifyingBoot);
        polled(&mut wizard, state(nonce, verifying));
        lose(&mut wizard);
        assert_eq!(wizard.page, Page::Progress(Progress::Unknown));
    }

    /// Drives the turn loop's clock until `page`, polling as it does.
    fn drive(front: &mut Front, page: Page, now: &mut u64) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while front.wizard.page != page {
            assert!(Instant::now() < deadline, "{:?}", front.wizard.page);
            front.receive();
            if front.wizard.page == page {
                break;
            }
            if front.wizard.executing.is_some() {
                front.poll(*now);
            }
            *now += POLL;
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// A front end showing the recovery key of a `recovering` service that
    /// closes after `replies` answers, the key its seventh.
    fn at_recovery_key(name: &str, replies: usize) -> (Front, PathBuf, u64) {
        let intake = intake(name, replies, recovering());
        let mut front = Front::new();
        front.key("Return", &intake);
        settle(&mut front, Page::Destinations);
        front.key("Down", &intake);
        front.key("Return", &intake);
        let deadline = Instant::now() + Duration::from_secs(20);
        while front.wizard.catalog != Catalog::Listed {
            assert!(Instant::now() < deadline);
            front.receive();
            std::thread::sleep(Duration::from_millis(1));
        }
        for chord in ["a", "l", "Tab", "h", "Tab", "Tab", "Return"] {
            front.key(chord, &intake);
        }
        settle(&mut front, Page::Review);
        let storage = front.wizard.plan.as_ref().map(|plan| plan.storage());
        assert_eq!(
            storage,
            Some(td_install::installation_plan::Storage::DeviceBound)
        );
        front.key("Return", &intake);
        let mut now = 0;
        drive(&mut front, Page::Recovery(KeyStep::Shown), &mut now);
        (front, intake, now)
    }

    #[test]
    fn the_window_has_the_key_acknowledged_over_its_connection_to_completion() {
        let (mut front, intake, mut now) = at_recovery_key("front-recovery", usize::MAX);
        assert_eq!(front.wizard.recovery, Some(key(KEY)));
        front.key("Return", &intake);
        assert_eq!(front.wizard.asked, None);
        front.key("Return", &intake);
        assert_eq!(front.wizard.asked, Some(Asked::Acknowledge));
        drive(&mut front, Page::Progress(Progress::Finishing), &mut now);
        assert!(front.wizard.recovery.is_none());
        drive(&mut front, Page::Complete, &mut now);
        front.key("Return", &intake);
        let deadline = Instant::now() + Duration::from_secs(20);
        while front.wizard.power != Power::Accepted(Ending::Restart) {
            assert!(Instant::now() < deadline, "{:?}", front.wizard.power);
            front.receive();
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn the_window_says_what_a_lost_connection_leaves_of_the_installation() {
        // Gone once the key is shown: not finished, withdrawal unknown.
        let (mut front, _intake, mut now) = at_recovery_key("front-recovery-shown", 7);
        drive(&mut front, Page::Progress(Progress::Unconfirmed), &mut now);
        assert!(front.service.is_none() && front.wizard.recovery.is_none());
        // Gone once the acknowledgement is taken: unknown.
        let (mut front, intake, mut now) = at_recovery_key("front-recovery-acknowledged", 8);
        front.key("Return", &intake);
        front.key("Return", &intake);
        drive(&mut front, Page::Progress(Progress::Unknown), &mut now);
        assert!(front.service.is_none());
    }

    /// A window over one end of a socket pair: no compositor reads it.
    fn window() -> (Window, UnixStream) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        (
            Window::new(ours, std::env::temp_dir(), false).unwrap(),
            theirs,
        )
    }

    #[test]
    fn f1_opens_the_key_list_which_keeps_every_key_from_the_pages() {
        let (mut window, _peer) = window();
        window.front.wizard = listed();
        window.dirty = false;
        window.chord(keys::CHORD.into()).unwrap();
        assert!(window.key_list.is_open());
        assert!(window.dirty);
        assert_eq!(window.key_list.help().first(), 0);
        // A reading key moves the list, not the disk selection.
        window.dirty = false;
        window.chord("Down".into()).unwrap();
        assert!(window.dirty);
        assert_eq!(window.key_list.help().first(), 1);
        assert_eq!(window.front.wizard.selected, None);
        // A key the page binds, and one nobody does, change nothing and
        // paint nothing.
        window.dirty = false;
        for chord in ["Return", "Tab", "Left", "x"] {
            window.chord(chord.into()).unwrap();
        }
        assert!(!window.dirty);
        assert!(window.key_list.is_open());
        assert_eq!(window.front.wizard.page, Page::Destinations);
        assert_eq!(window.front.wizard.detail, 0);
        // Escape closes the list and goes nowhere else.
        window.chord("Escape".into()).unwrap();
        assert!(!window.key_list.is_open());
        assert!(window.dirty);
        assert_eq!(window.front.wizard.page, Page::Destinations);
        // F1 closes it as it opens it; the page hears neither.
        window.chord(keys::CHORD.into()).unwrap();
        window.chord(keys::CHORD.into()).unwrap();
        assert!(!window.key_list.is_open());
        assert_eq!(window.front.wizard.page, Page::Destinations);
        // Closed, the page has its keys again.
        window.chord("Down".into()).unwrap();
        assert_eq!(window.front.wizard.selected, Some(0));
    }

    #[test]
    fn held_keys_repeat_movement_and_typing_but_never_a_step() {
        for chord in [
            "Up",
            "Down",
            "Left",
            "Right",
            "PageUp",
            "PageDown",
            "Backspace",
            "Delete",
            "a",
            "7",
            "-",
            " ",
        ] {
            assert!(repeats(chord), "{chord}");
        }
        for chord in [
            "Return", "Escape", "Tab", "S-Tab", "Home", "End", "F1", "F12", "C-a", "ab", "\t", "",
        ] {
            assert!(!repeats(chord), "{chord}");
        }
        let (mut window, _peer) = window();
        window.front.wizard = listed();
        assert!(window.chord("Down".into()).unwrap());
        assert!(!window.chord("Return".into()).unwrap());
        // The key list repeats only while it scrolls, and a key that
        // closes it repeats nowhere.
        window.chord("Escape".into()).unwrap();
        assert!(!window.chord(keys::CHORD.into()).unwrap());
        assert!(window.chord("Down".into()).unwrap());
        assert!(!window.chord("Return".into()).unwrap());
        assert!(!window.chord("q".into()).unwrap());
        assert!(!window.key_list.is_open());
        assert!(!window.chord(td_ui::theme::CHORD.into()).unwrap());
    }

    /// The few keys the repeat test presses, in the compositor's keymap
    /// form: q, Return, j and Down, at evdev codes 16, 28, 36 and 108.
    const KEYMAP: &str = "xkb_keymap {\n\
        xkb_keycodes \"t\" {\n\
        minimum = 8;\n\
        maximum = 255;\n\
        <AD01> = 24; <RTRN> = 36; <AC07> = 44; <DOWN> = 116;\n\
        };\n\
        xkb_types \"t\" {\n\
        type \"ONE_LEVEL\" {\n\
        modifiers = none;\n\
        level_name[Level1] = \"Base\";\n\
        };\n\
        };\n\
        xkb_compatibility \"t\" {\n\
        };\n\
        xkb_symbols \"t\" {\n\
        key <AD01> { [ q ] };\n\
        key <RTRN> { [ Return ] };\n\
        key <AC07> { [ j ] };\n\
        key <DOWN> { [ Down ] };\n\
        };\n\
        };\n";

    /// Presses `key` at `now` as the seat would: translated by the
    /// client's keymap, then through the window's own press path.
    fn press(window: &mut Window, key: u32, now: u64) {
        window.clock = now;
        let stroke = window.client.input_mut().key(key, true).unwrap().unwrap();
        window.press(key, stroke).unwrap();
    }

    #[test]
    fn a_held_key_repeats_on_idle_turns_until_released_or_the_list_closes() {
        let (mut window, _peer) = window();
        let input = window.client.input_mut();
        input.map = Some(td_ui::keyboard::Keymap::parse(KEYMAP).unwrap());
        input.focus(&[], true).unwrap();
        input.modifiers(td_ui::keyboard::Modifiers::default());
        input.timing(25, 600, 0).unwrap();
        window.front.wizard = listed();
        press(&mut window, 108, 0);
        assert_eq!(window.front.wizard.selected, Some(0));
        // Not before the delay, and not on a turn whose queue was full.
        window.end_turn(599, true).unwrap();
        window.end_turn(600, false).unwrap();
        assert_eq!(window.front.wizard.selected, Some(0));
        window.end_turn(600, true).unwrap();
        assert_eq!(window.front.wizard.selected, Some(1));
        // Held at the list's end it still repeats, moving nothing.
        window.end_turn(640, true).unwrap();
        assert_eq!(window.front.wizard.selected, Some(1));
        window.client.input_mut().key(108, false).unwrap();
        window.end_turn(5000, true).unwrap();
        assert!(window.client.repeat(10_000).unwrap().is_none());
        // Return arms nothing, so holding it asks for nothing twice.
        window.front.wizard = listed();
        press(&mut window, 28, 6000);
        assert!(window.client.repeat(10_000).unwrap().is_none());
        window.client.input_mut().key(28, false).unwrap();
        // A reading key scrolling the key list repeats; a click closing
        // the list stops it, so nothing reaches the page under it.
        window.front.wizard = listed();
        window.chord(keys::CHORD.into()).unwrap();
        press(&mut window, 36, 11_000);
        assert_eq!(window.key_list.help().first(), 1);
        window.pointer(pointer::Event::Button {
            serial: 2,
            button: BUTTON_LEFT,
            pressed: true,
        });
        assert!(!window.key_list.is_open());
        window.end_turn(20_000, true).unwrap();
        assert_eq!(window.front.wizard.selected, None);
        assert!(window.client.repeat(30_000).unwrap().is_none());
        // q closes the open list on its press and repeats nowhere.
        window.client.input_mut().key(36, false).unwrap();
        window.chord(keys::CHORD.into()).unwrap();
        press(&mut window, 16, 31_000);
        assert!(!window.key_list.is_open());
        assert!(window.client.repeat(40_000).unwrap().is_none());
    }

    #[test]
    fn a_click_hits_the_rows_the_last_frame_showed_not_a_pending_move() {
        let at = |x: i64, y: i64| pointer::Event::Motion((x * 256) as i32, (y * 256) as i32);
        let (mut window, _peer) = window();
        window.front.wizard = listed();
        window.front.wizard.disks = (0..12)
            .map(|index| disk(&format!("vd{}", (b'a' + index) as char)))
            .collect();
        // Shown from the first disk; a selection of the last, not yet
        // drawn, would reveal the list's end.
        window.front.wizard.selected = Some(11);
        window.pointer(at(100, 4 * 24 + 5));
        window.pointer(pointer::Event::Button {
            serial: 1,
            button: BUTTON_LEFT,
            pressed: true,
        });
        assert_eq!(window.front.wizard.selected, Some(0));
    }

    #[test]
    fn a_click_on_a_listed_disk_selects_it_and_nothing_else_does() {
        let at = |x: i64, y: i64| pointer::Event::Motion((x * 256) as i32, (y * 256) as i32);
        let press = pointer::Event::Button {
            serial: 1,
            button: BUTTON_LEFT,
            pressed: true,
        };
        let (mut window, _peer) = window();
        window.front.wizard = listed();
        // The list's rows start four chrome rows down, 24 pixels each:
        // vdb's row, then vda's.
        window.pointer(at(100, 4 * 24 + 24 + 5));
        window.dirty = false;
        window.pointer(press);
        assert_eq!(window.front.wizard.selected, Some(1));
        assert!(window.dirty);
        window.pointer(at(100, 4 * 24 + 5));
        window.pointer(press);
        assert_eq!(window.front.wizard.selected, Some(0));
        // The selected row again, an empty row, the heading and the
        // detail change nothing and paint nothing.
        for (x, y) in [
            (100, 4 * 24 + 5),
            (100, 4 * 24 + 3 * 24 + 5),
            (100, 30),
            (100, 400),
        ] {
            window.dirty = false;
            window.pointer(at(x, y));
            window.pointer(press);
            assert_eq!(window.front.wizard.selected, Some(0));
            assert!(!window.dirty);
        }
        // A release and the right button select nothing.
        window.pointer(at(100, 4 * 24 + 24 + 5));
        for event in [
            pointer::Event::Button {
                serial: 1,
                button: BUTTON_LEFT,
                pressed: false,
            },
            pointer::Event::Button {
                serial: 1,
                button: 273,
                pressed: true,
            },
        ] {
            window.pointer(event);
        }
        assert_eq!(window.front.wizard.selected, Some(0));
        // Off the destination step a click on the same place is nobody's.
        window.front.wizard.page = Page::Welcome;
        window.pointer(press);
        assert_eq!(window.front.wizard.selected, Some(0));
    }

    #[test]
    fn each_page_offers_the_step_buttons_its_keys_take() {
        let both = |back, next, enabled| Steps {
            back: Some(back),
            next: Some((next, enabled)),
        };
        let mut wizard = Wizard::new();
        assert_eq!(
            wizard.steps(),
            Steps {
                back: Some("Reinstall"),
                next: Some(("Fresh install", true)),
            }
        );
        let mut wizard_listed = listed();
        assert_eq!(wizard_listed.steps(), both("Back", "Next", false));
        wizard_listed.key("Down");
        assert_eq!(wizard_listed.steps(), both("Back", "Next", true));
        wizard_listed.key("Return");
        assert_eq!(wizard_listed.page, Page::Settings);
        assert_eq!(wizard_listed.steps(), both("Back", "Review", true));
        // Next on settings asks for the review from any field, as Return
        // on the time zone does; with the form unfinished it says why.
        assert_eq!(wizard_listed.draft.focused(), 0);
        assert_eq!(wizard_listed.go(Go::Next), Action::None);
        assert_eq!(
            wizard_listed.notice,
            Some("Enter a username before review.")
        );
        assert_eq!(wizard_listed.go(Go::Back), Action::None);
        assert_eq!(wizard_listed.page, Page::Destinations);
        wizard.page = Page::Waiting;
        assert_eq!(
            wizard.steps(),
            Steps {
                back: Some("Back"),
                next: None,
            }
        );
        assert_eq!(wizard.go(Go::Back), Action::Abandon);
        assert_eq!(wizard.page, Page::Welcome);
        wizard.page = Page::Progress(Progress::Consent);
        assert_eq!(wizard.steps().back, Some("Withdraw"));
        assert_eq!(wizard.steps().next, None);
        for page in [Page::Unavailable, Page::Refused("refused")] {
            wizard.page = page;
            assert_eq!(wizard.steps().back, Some("Back"));
            assert_eq!(wizard.steps().next, None);
        }
        // Install, and Done, are disabled while their request is out.
        wizard.page = Page::Review;
        assert_eq!(wizard.steps(), both("Back", "Install", true));
        wizard.executing = Some([1; 32]);
        assert_eq!(wizard.steps(), both("Back", "Install", false));
        wizard.page = Page::Recovery(KeyStep::Shown);
        assert_eq!(
            wizard.steps(),
            Steps {
                back: None,
                next: Some(("Next", true))
            }
        );
        wizard.page = Page::Recovery(KeyStep::Kept);
        assert_eq!(wizard.steps(), both("Back", "Done", true));
        // Once said kept, the key is not shown again.
        wizard.acknowledging = true;
        assert_eq!(
            wizard.steps(),
            Steps {
                back: None,
                next: Some(("Done", false))
            }
        );
        for page in [
            Page::Progress(Progress::Unknown),
            Page::Recovery(KeyStep::Asking),
            Page::Complete,
        ] {
            wizard.page = page;
            assert_eq!(wizard.steps(), Steps::default());
        }
    }

    #[test]
    fn review_confirmation_requires_the_same_plan_painted_and_settled() {
        let (mut window, _peer) = window();
        let mut wizard = filled();
        wizard.key("Return");
        let plan = reviewed(&wizard);
        wizard.sent(Asked::Review);
        wizard.answered(Ok(Answer::Reviewed(plan)));
        window.front.wizard = wizard;
        assert!(!window.review_confirmable());
        window.chord("Return".into()).unwrap();
        assert!(window.front.wizard.execute.is_none());
        window.presented(true);
        window.clock += SETTLE - 1;
        assert!(!window.review_confirmable());
        window.clock += 1;
        assert!(window.review_confirmable());
        window.shown_review = Some(([0xff; 32], false));
        assert!(!window.review_confirmable());
        window.presented(true);
        assert!(!window.review_confirmable());
        window.clock += SETTLE;
        assert!(window.review_confirmable());
    }

    /// The first Return on a disk that does not look empty says so, and the
    /// second erases it only once that has been shown as long as a review.
    #[test]
    fn a_disk_that_does_not_look_empty_is_erased_by_a_second_return() {
        for (contents, preserve, asks) in [
            (Contents::Empty, false, false),
            (Contents::Unknown, false, true),
            (Contents::Unread, false, true),
            (Contents::named("Btrfs").unwrap(), false, true),
            (Contents::named("td system").unwrap(), true, false),
        ] {
            let mut wizard = filled();
            wizard.key("Return");
            let plan = reviewed(&wizard);
            wizard.proposal = None;
            wizard.sent(Asked::Review);
            wizard.answered(Ok(Answer::Reviewed(plan.clone())));
            wizard.preserve = preserve;
            wizard.disks.get_mut(1).unwrap().contents = contents;
            assert_eq!(wizard.state().ends_with(" erase=ask"), asks);
            wizard.key("Return");
            assert_eq!(wizard.execute.is_none(), asks);
            if !asks {
                continue;
            }
            assert_eq!(wizard.review_notice, Some(LOOK));
            assert!(wizard.state().ends_with(" erase=again"));
            assert_eq!(wizard.steps().next, Some(("Erase disk", true)));

            let (mut window, _peer) = window();
            window.front.wizard = wizard;
            window.presented(true);
            window.clock += SETTLE;
            assert!(window.review_confirmable());
            // Another review of the same disk asks again.
            window.front.wizard.key("Escape");
            let mut wizard = std::mem::replace(&mut window.front.wizard, Wizard::new());
            wizard.withdraw = None;
            wizard.awaited = true;
            wizard.sent(Asked::Review);
            wizard.answered(Ok(Answer::Reviewed(plan)));
            assert_eq!(wizard.page, Page::Review);
            assert!(!wizard.looked);
            window.front.wizard = wizard;
            window.presented(true);
            window.clock += SETTLE;
            window.chord("Return".into()).unwrap();
            assert!(window.front.wizard.looked);
            // A double tap's second press, before the frame or right after.
            for _ in 0..2 {
                window.chord("Return".into()).unwrap();
                assert!(window.front.wizard.execute.is_none());
                assert_eq!(window.front.wizard.page, Page::Review);
                window.presented(true);
            }
            window.clock += SETTLE;
            assert!(window.review_confirmable());
            window.front.wizard.key("Return");
            assert!(window.front.wizard.execute.is_some());
        }
    }
    #[test]
    fn the_key_is_said_kept_only_once_its_step_has_settled() {
        let (mut window, _peer) = window();
        let (mut wizard, _) = key_shown();
        wizard.key("Return");
        assert_eq!(wizard.page, Page::Recovery(KeyStep::Kept));
        window.front.wizard = wizard;
        // A Return pressed with the one that led here acknowledges nothing.
        window.chord("Return".into()).unwrap();
        assert!(!window.front.wizard.acknowledge);
        assert_eq!(window.front.wizard.page, Page::Recovery(KeyStep::Kept));
        window.presented(true);
        window.clock += SETTLE - 1;
        window.chord("Return".into()).unwrap();
        assert!(!window.front.wizard.acknowledge);
        window.clock += 1;
        window.chord("Return".into()).unwrap();
        // Settled, it is said kept; with no service here it cannot be sent,
        // so the installation is shown not finished.
        assert_eq!(
            window.front.wizard.page,
            Page::Progress(Progress::Unconfirmed)
        );
    }

    /// A review's u acts only once the review has settled, once a press:
    /// a letter typed or held across the page change neither withdraws
    /// it nor reaches the settings drafts.
    #[test]
    fn the_storage_choice_waits_for_the_review_and_never_repeats() {
        let (mut window, _peer) = window();
        let mut wizard = filled();
        wizard.key("Return");
        let (disk, settings) = wizard.proposal.take().unwrap();
        wizard.sent(Asked::Review);
        let bound = crate::service::tests::bound_plan(&disk, &settings);
        wizard.answered(Ok(Answer::Reviewed(Box::new(bound))));
        window.front.wizard = wizard;
        assert!(!window.chord("u".into()).unwrap());
        assert_eq!(window.front.wizard.page, Page::Review);
        window.presented(true);
        window.clock += SETTLE;
        // It acts, and asks for no repeat that would type into a draft;
        // with no service here, its withdrawal finds the service gone.
        assert!(!window.chord("u".into()).unwrap());
        assert_ne!(window.front.wizard.page, Page::Review);
        assert!(window.front.wizard.unencrypted);
    }

    /// Notes the shown page as a presented frame would, and lets it be
    /// shown long enough for its buttons to take a press.
    fn shown_settled(window: &mut Window) {
        window.presented(true);
        window.clock += SETTLE;
    }

    /// The step button's left edge on the footer row, if it is enabled.
    fn slot(window: &Window, go: Go) -> Option<i64> {
        let surface = window.surface().unwrap();
        let footer = surface.height as i64 - 12;
        let nav = Nav::new(surface, window.front.wizard.steps())?;
        (0..surface.width as i64).find(|x| nav.hit(*x, footer) == Some(go))
    }

    #[test]
    fn both_welcome_buttons_choose_their_installation_mode_by_pointer() {
        for (go, preserve) in [(Go::Back, true), (Go::Next, false)] {
            let (mut window, _peer) = window();
            window.front.wizard = Wizard::new();
            shown_settled(&mut window);
            let x = slot(&window, go).unwrap() + 4;
            let y = window.surface().unwrap().height as i64 - 12;
            window.pointer(pointer::Event::Motion((x * 256) as i32, (y * 256) as i32));
            for pressed in [true, false] {
                window.pointer(pointer::Event::Button {
                    serial: 1,
                    button: BUTTON_LEFT,
                    pressed,
                });
            }
            assert_eq!(window.front.wizard.preserve, preserve);
            assert_ne!(window.front.wizard.page, Page::Welcome);
        }
    }

    #[test]
    fn a_step_button_acts_on_the_release_over_the_one_pressed() {
        let at = |x: i64, y: i64| pointer::Event::Motion((x * 256) as i32, (y * 256) as i32);
        let button = |pressed| pointer::Event::Button {
            serial: 1,
            button: BUTTON_LEFT,
            pressed,
        };
        let (mut window, _peer) = window();
        let footer = window.surface().unwrap().height as i64 - 12;
        window.front.wizard = listed();
        // Next is disabled with no disk selected: no target, nothing done.
        assert_eq!(slot(&window, Go::Next), None);
        window.front.wizard.key("Down");
        let next = slot(&window, Go::Next).unwrap();
        let back = slot(&window, Go::Back).unwrap();
        assert!(back < next);
        // Not yet presented, nothing is a target; presented but not yet
        // settled, neither.
        window.pointer(at(back + 4, footer));
        window.pointer(button(true));
        window.pointer(button(false));
        window.presented(true);
        window.pointer(button(true));
        window.pointer(button(false));
        assert_eq!(window.front.wizard.page, Page::Destinations);
        window.clock += SETTLE;
        // Pressed on Next, released on Back: nothing.
        window.pointer(at(next + 4, footer));
        window.pointer(button(true));
        window.pointer(at(back + 4, footer));
        window.pointer(button(false));
        assert_eq!(window.front.wizard.page, Page::Destinations);
        // A key between the press and its release leaves nothing.
        window.pointer(button(true));
        window.chord("PageDown".into()).unwrap();
        window.pointer(button(false));
        assert_eq!(window.front.wizard.page, Page::Destinations);
        // A frame too small for its page paints no buttons to press.
        window.presented(false);
        window.pointer(button(true));
        window.pointer(button(false));
        assert_eq!(window.front.wizard.page, Page::Destinations);
        shown_settled(&mut window);
        // Pressed and released on Back: back to welcome.
        window.pointer(button(true));
        assert_eq!(window.front.wizard.page, Page::Destinations);
        window.dirty = false;
        window.pointer(button(false));
        assert_eq!(window.front.wizard.page, Page::Welcome);
        assert!(window.dirty);
        // A release with nothing pressed, and one after the pointer left,
        // do nothing.
        window.front.wizard = listed();
        window.front.wizard.key("Down");
        window.front.wizard.catalog = Catalog::Listed;
        shown_settled(&mut window);
        window.pointer(at(next + 4, footer));
        window.pointer(button(false));
        window.pointer(button(true));
        window.pointer(pointer::Event::Leave(1));
        window.pointer(at(next + 4, footer));
        window.pointer(button(false));
        assert_eq!(window.front.wizard.page, Page::Destinations);
        // A double click on Next takes one step: the second press lands
        // on the next page before it has settled.
        window.pointer(button(true));
        window.pointer(button(false));
        assert_eq!(window.front.wizard.page, Page::Settings);
        window.presented(true);
        window.clock += 200;
        window.pointer(button(true));
        window.pointer(button(false));
        assert_eq!(window.front.wizard.page, Page::Settings);
        assert_eq!(window.front.wizard.notice, None);
        // A press on one page and its release on another do nothing.
        window.clock += SETTLE;
        window.pointer(at(back + 4, footer));
        window.pointer(button(true));
        // An answer, not a key, moves the page under the held press; the
        // new page's Back, on the same pixels, is not the one pressed.
        window.front.wizard.key("Escape");
        assert_eq!(window.front.wizard.page, Page::Destinations);
        shown_settled(&mut window);
        window.pointer(button(false));
        assert_eq!(window.front.wizard.page, Page::Destinations);
    }

    #[test]
    fn buttons_settle_from_when_their_page_is_shown_and_follow_its_frame() {
        let at = |x: i64, y: i64| pointer::Event::Motion((x * 256) as i32, (y * 256) as i32);
        let (mut window, _peer) = window();
        let footer = window.surface().unwrap().height as i64 - 12;
        window.front.wizard = listed();
        window.front.wizard.key("Down");
        let back = slot(&window, Go::Back).unwrap();
        window.pointer(at(back + 4, footer));
        // A redraw of the same page keeps the time it was first shown.
        window.presented(true);
        window.clock += SETTLE - 1;
        window.presented(true);
        window.clock += 1;
        assert_eq!(window.target(), Some(Target::Step(Go::Back)));
        // Its buttons changed since the frame on screen: none until the
        // next frame shows them.
        window.front.wizard.selected = None;
        assert_eq!(window.target(), None);
        window.presented(true);
        assert_eq!(window.target(), Some(Target::Step(Go::Back)));
        // A turn's end moves the clock, so a page an answer brings in
        // settles from when it is drawn.
        let now = window.clock + 10_000;
        window.end_turn(now, false).unwrap();
        assert_eq!(window.clock, now);
        window.front.wizard.page = Page::Waiting;
        window.presented(true);
        assert_eq!(window.target(), None);
        window.clock += SETTLE;
        assert_eq!(window.target(), Some(Target::Step(Go::Back)));
    }

    #[test]
    fn a_click_on_restart_or_power_off_asks_once_while_an_ending_may_be_asked() {
        let at = |x: i64, y: i64| pointer::Event::Motion((x * 256) as i32, (y * 256) as i32);
        let click = |window: &mut Window| {
            for pressed in [true, false] {
                window.pointer(pointer::Event::Button {
                    serial: 1,
                    button: BUTTON_LEFT,
                    pressed,
                });
            }
        };
        let (mut window, _peer) = window();
        window.front.wizard.page = Page::Complete;
        let surface = window.surface().unwrap();
        let page = CompletionPage::new(surface).unwrap();
        let (x, y) = (0..surface.width as i64)
            .flat_map(|x| (0..surface.height as i64).map(move |y| (x, y)))
            .find(|(x, y)| page.hit(*x, *y) == Some(Ending::PowerOff))
            .unwrap();
        shown_settled(&mut window);
        window.pointer(at(x + 2, y + 2));
        // Nothing complete, no ending may be asked: no target.
        click(&mut window);
        assert_eq!(window.front.wizard.power, Power::Offered);
        window.front.wizard.completed = Some([3; 32]);
        click(&mut window);
        assert_eq!(window.front.wizard.choice, Ending::PowerOff);
        assert!(matches!(
            window.front.wizard.power,
            Power::Wanted(Ending::PowerOff) | Power::Unavailable
        ));
        let after = window.front.wizard.power;
        window.front.wizard.choice = Ending::Restart;
        click(&mut window);
        assert_eq!(window.front.wizard.power, after);
        assert_eq!(window.front.wizard.choice, Ending::Restart);
    }

    #[test]
    fn a_click_that_changes_the_page_cancels_a_held_key() {
        let at = |x: i64, y: i64| pointer::Event::Motion((x * 256) as i32, (y * 256) as i32);
        let (mut window, _peer) = window();
        let input = window.client.input_mut();
        input.map = Some(td_ui::keyboard::Keymap::parse(KEYMAP).unwrap());
        input.focus(&[], true).unwrap();
        input.modifiers(td_ui::keyboard::Modifiers::default());
        input.timing(25, 600, 0).unwrap();
        window.front.wizard = listed();
        press(&mut window, 108, 0);
        assert_eq!(window.front.wizard.selected, Some(0));
        window.pointer(at(100, 5 * 24 + 5));
        window.pointer(pointer::Event::Button {
            serial: 1,
            button: BUTTON_LEFT,
            pressed: true,
        });
        assert_eq!(window.front.wizard.selected, Some(1));
        assert!(window.client.repeat(100_000).unwrap().is_none());
    }

    #[test]
    fn a_button_cancels_a_held_key_and_a_press_on_the_open_key_list_is_none() {
        let at = |x: i64, y: i64| pointer::Event::Motion((x * 256) as i32, (y * 256) as i32);
        let (mut window, _peer) = window();
        let footer = window.surface().unwrap().height as i64 - 12;
        let input = window.client.input_mut();
        input.map = Some(td_ui::keyboard::Keymap::parse(KEYMAP).unwrap());
        input.focus(&[], true).unwrap();
        input.modifiers(td_ui::keyboard::Modifiers::default());
        input.timing(25, 600, 0).unwrap();
        window.front.wizard = listed();
        press(&mut window, 108, 0);
        shown_settled(&mut window);
        let back = slot(&window, Go::Back).unwrap();
        window.pointer(at(back + 4, footer));
        for pressed in [true, false] {
            window.pointer(pointer::Event::Button {
                serial: 1,
                button: BUTTON_LEFT,
                pressed,
            });
        }
        assert_eq!(window.front.wizard.page, Page::Welcome);
        assert!(window.client.repeat(100_000).unwrap().is_none());
        // With the key list open the press only closes it.
        window.front.wizard = listed();
        shown_settled(&mut window);
        window.chord(keys::CHORD.into()).unwrap();
        for pressed in [true, false] {
            window.pointer(pointer::Event::Button {
                serial: 1,
                button: BUTTON_LEFT,
                pressed,
            });
        }
        assert!(!window.key_list.is_open());
        assert_eq!(window.front.wizard.page, Page::Destinations);
    }

    #[test]
    fn the_settings_form_takes_clicks_and_its_open_list_the_wheel() {
        let at = |x: i64, y: i64| pointer::Event::Motion((x * 256) as i32, (y * 256) as i32);
        let press = |window: &mut Window| {
            for pressed in [true, false] {
                window.pointer(pointer::Event::Button {
                    serial: 1,
                    button: BUTTON_LEFT,
                    pressed,
                });
            }
        };
        let (mut window, _peer) = window();
        window.front.wizard = listed();
        window.front.wizard.key("Down");
        window.front.wizard.key("Return");
        assert_eq!(window.front.wizard.page, Page::Settings);
        shown_settled(&mut window);
        let zones: Vec<String> = (0..12).map(|index| format!("Zone/{index:02}")).collect();
        window.front.wizard.draft.offer(zones);
        window.front.wizard.catalog = Catalog::Listed;
        // The time zone's row, the fourth field, opens its list.
        window.pointer(at(100, 17 * 24 + 5));
        press(&mut window);
        assert!(window.front.wizard.draft.is_open());
        // The 257th event refuses the frame. A later event in that
        // same frame must not start scrolling the list again.
        window.dirty = false;
        for _ in 0..258 {
            window.pointer(pointer::Event::Discrete(0, 1));
        }
        window.pointer(pointer::Event::Frame);
        assert!(!window.dirty, "over-budget frame scrolled the chooser");
        // The wheel scrolls it; Escape closes it and stays on the page.
        for event in [pointer::Event::Axis(0, 3 * 16 * 256), pointer::Event::Frame] {
            window.pointer(event);
        }
        assert!(window.dirty);
        window.chord("Escape".into()).unwrap();
        assert!(!window.front.wizard.draft.is_open());
        assert_eq!(window.front.wizard.page, Page::Settings);
        // Open again, a click on the step buttons only closes the list.
        window.pointer(at(100, 17 * 24 + 5));
        press(&mut window);
        let surface = window.surface().unwrap();
        let footer = surface.height as i64 - 12;
        let nav = Nav::new(surface, window.front.wizard.steps()).unwrap();
        let back = (0..surface.width as i64)
            .find(|x| nav.hit(*x, footer) == Some(Go::Back))
            .unwrap();
        window.pointer(at(back + 4, footer));
        press(&mut window);
        assert!(!window.front.wizard.draft.is_open());
        assert_eq!(window.front.wizard.page, Page::Settings);
        // Closed, Back is Back.
        press(&mut window);
        assert_eq!(window.front.wizard.page, Page::Destinations);
        // A click on the username field focuses it.
        window.front.wizard.key("Return");
        window.front.wizard.draft.key("Tab");
        window.pointer(at(100, 5 * 24 + 5));
        press(&mut window);
        assert_eq!(window.front.wizard.draft.focused(), 0);
    }

    #[test]
    fn an_open_list_keeps_its_return_and_closes_when_settings_is_left() {
        let mut wizard = filled();
        // Return that closes the list proposes nothing; the next does.
        wizard.key(" ");
        assert!(wizard.draft.is_open());
        wizard.key("Return");
        assert!(!wizard.draft.is_open());
        assert_eq!(wizard.proposal, None);
        wizard.key("Return");
        assert!(wizard.proposal.is_some());
        // A turn's end on settings leaves the list open; a review that
        // arrives while it is open takes it away, keeping its choice.
        let (mut window, _peer) = window();
        window.front.wizard = filled();
        window.front.wizard.key(" ");
        window.front.wizard.key("Down");
        window.end_turn(1, false).unwrap();
        assert!(window.front.wizard.draft.is_open());
        let chosen = window.front.wizard.draft.values()[3].to_string();
        window.front.wizard.page = Page::Review;
        window.dirty = false;
        window.end_turn(1, false).unwrap();
        assert!(!window.front.wizard.draft.is_open());
        assert_eq!(window.front.wizard.draft.values()[3], chosen);
        assert!(window.dirty);
    }

    #[test]
    fn a_seek_leaves_the_step_buttons_their_first_click() {
        let at = |x: i64, y: i64| pointer::Event::Motion((x * 256) as i32, (y * 256) as i32);
        let (mut window, _peer) = window();
        window.front.wizard = filled();
        assert_eq!(window.front.wizard.draft.focused(), TIME_ZONE);
        window.chord("E".into()).unwrap();
        shown_settled(&mut window);
        let footer = window.surface().unwrap().height as i64 - 12;
        let back = slot(&window, Go::Back).unwrap();
        window.pointer(at(back + 4, footer));
        for pressed in [true, false] {
            window.pointer(pointer::Event::Button {
                serial: 1,
                button: BUTTON_LEFT,
                pressed,
            });
        }
        assert_eq!(window.front.wizard.page, Page::Destinations);
    }

    #[test]
    fn a_left_press_closes_the_key_list_and_the_pointer_drives_nothing_else() {
        let button = |button, pressed| pointer::Event::Button {
            serial: 1,
            button,
            pressed,
        };
        let (mut window, _peer) = window();
        window.front.wizard = listed();
        // Closed, a press is nobody's.
        window.dirty = false;
        window.pointer(button(BUTTON_LEFT, true));
        window.pointer(button(BUTTON_LEFT, false));
        assert!(!window.dirty);
        assert!(!window.key_list.is_open());
        window.chord(keys::CHORD.into()).unwrap();
        assert!(window.key_list.is_open());
        // Motion, the wheel, a right press and a release leave it open.
        window.dirty = false;
        for event in [
            pointer::Event::Motion(256, 256),
            pointer::Event::Axis(0, 2560),
            pointer::Event::Frame,
            button(273, true),
            button(273, false),
            button(BUTTON_LEFT, false),
        ] {
            window.pointer(event);
        }
        assert!(window.key_list.is_open());
        assert!(!window.dirty);
        // A left press closes it and repaints; the page hears nothing.
        window.pointer(button(BUTTON_LEFT, true));
        assert!(!window.key_list.is_open());
        assert!(window.dirty);
        window.pointer(button(BUTTON_LEFT, false));
        assert_eq!(window.front.wizard.page, Page::Destinations);
        assert_eq!(window.front.wizard.selected, None);
    }
}
