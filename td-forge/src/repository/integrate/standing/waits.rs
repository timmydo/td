//! What an approved branch waits for, in words (DESIGN.md, "Private review CGI").
use super::*;
use opinion::{family::Lacks, Holder};

/// A sentence, and what is due after that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) struct Waits {
    first: &'static str,
    then: &'static str,
    /// The model family it needs a review of, said between the two.
    family: Option<Lacks>,
    /// It says how the review stands.
    pub(in super::super) review: bool,
    /// It waits for an issue, of which the gate says more.
    pub(in super::super) issue: bool,
}

impl std::fmt::Display for Waits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.first)?;
        if let Some(family) = self.family {
            write!(f, "{family}")?;
        }
        f.write_str(self.then)
    }
}

/// The owner's to land, by hand.
pub(in super::super) const PART: Waits = Waits {
    first: "Only its first commits are selected: yours to land",
    then: "",
    family: None,
    review: false,
    issue: false,
};

/// What the full check on the current main is behind.
const THEN: &str = ". After that it needs the full check on the current main";
const GIVEN_UP: &str =
    "Check ended twice without a result: lands once a new push or a retry passes";
const SEARCHED: &str = "Failed together with others, which are checked in halves to find why";
const FIX: &str = "Waiting for a fix: a review asks for one";
const HELD: &str = "Waiting for a fix: the owner asked for one";
const STOPPED: &str = "Waiting for a fix: an agent holds it";

/// What kept the last try to land what had passed from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum Lack {
    Room,
    Disk,
}

impl Lack {
    pub(in super::super) const ALL: &[Self] = &[Self::Room, Self::Disk];

    pub(in super::super) fn note(self) -> &'static notes::Note {
        match self {
            Self::Room => &notes::NO_ROOM,
            Self::Disk => &notes::NO_DISK,
        }
    }

    /// What follows that the checks passed.
    pub(in super::super) fn says(self) -> &'static str {
        match self {
            Self::Room => ", but the repository is full: lands once the operator makes room with repack-main or more memory",
            Self::Disk => ", but the forge's disk is full: lands once the operator frees space on it",
        }
    }
}

impl Mark {
    /// Whether only a review keeps it out of the line.
    pub(in super::super) fn lacking(&self) -> bool {
        let failed = self.given_up || self.waits.as_ref().is_some_and(Main::failed);
        let whole = self.pending() && !failed && !self.part;
        let stopped = self.gate.asks_fix() || self.gate.awaits.holds();
        whole && !stopped && (self.gate.missing() || self.reviewing())
    }

    /// How the review stands that the candidate lacks.
    fn lacks(&self) -> Option<&'static str> {
        match self.review {
            _ if !self.gate.missing() => None,
            Progress::Reviewing => Some("Waiting for its review: an agent reads it now"),
            Progress::Offline if self.gate.lacks().is_some() => {
                Some("Waiting for an agent's review: no reviewer for it is connected")
            }
            Progress::Offline => Some("Waiting for an agent's review: no reviewer is connected"),
            Progress::Failed => {
                Some("Waiting for an agent's review: it failed twice, ask for another")
            }
            Progress::None | Progress::Wanted => Some("Waiting for an agent's review"),
        }
    }

    /// The state of the full check on the current main, if a landing still
    /// needs one though the candidate's own checks passed.
    pub(in super::super) fn unmet(&self, state: &str) -> Option<&Check> {
        let main = self.waits.as_ref().filter(|_| state == "pass");
        main.map(|main| &main.check)
    }

    /// What a branch waits for that is neither on hold nor in a group.
    /// `state` is the PR's, or why the push could not be prepared.
    pub(in super::super) fn wanting(&self, state: &str) -> Waits {
        let says = |first| Waits {
            first,
            then: "",
            family: None,
            review: false,
            issue: false,
        };
        let main = self.unmet(state);
        let then = if main.is_some() || self.later {
            THEN
        } else {
            ""
        };
        let review = |first| Waits {
            first,
            then,
            family: self.gate.lacks(),
            review: true,
            issue: false,
        };
        let after = "Approved to land when ready, after the PR below";
        match state {
            "conflict" => says("Conflicts with main: lands once a push resolves that"),
            "clash" => says("Conflicts with the PR below: lands once a push resolves that"),
            "waits" => says(after),
            "nonlinear" | "headers" | "empty" => {
                says("Its commits cannot be put on main: lands once a push changes that")
            }
            "stale" | "landed" | "unprepared" => {
                says("Approved to land when ready: being prepared")
            }
            _ if self.part => PART,
            _ if self.gate.held == Some(Holder::Owner) => says(HELD),
            _ if self.gate.held == Some(Holder::Agent) => says(STOPPED),
            _ if self.gate.wait => says(FIX),
            _ if self.given_up || main.is_some_and(Check::given_up) => says(GIVEN_UP),
            "fail" => says("Check failed: lands once a new push or a retry passes"),
            _ if main.is_some_and(Check::failed) => {
                says("Check failed on the current main: lands once a new push or a retry passes")
            }
            _ if self.gate.awaits.holds() => Waits {
                issue: true,
                ..says("Waits for an issue")
            },
            "stacked" => says(after),
            "pass" => match (self.lacks(), main) {
                (Some(lacks), _) => review(lacks),
                _ if self.reviewing() => Waits {
                    then,
                    ..says("Waiting for another review")
                },
                (_, None) => match self.lack {
                    Some(lack) => Waits {
                        then: lack.says(),
                        ..says("Checks passed")
                    },
                    None => says("Checks passed: lands in its turn"),
                },
                _ if self.consent.searched.is_some() => says(SEARCHED),
                (_, Some(check)) if check.state == "running" => {
                    says("Its full check on the current main runs now")
                }
                _ => says("Waiting for the full check on the current main: its checks passed on an older one"),
            },
            _ => match self.lacks() {
                Some(_) => Waits {
                    family: self.gate.lacks(),
                    then,
                    ..says("Lands when checks pass and an agent's review allows it")
                },
                _ if self.consent.searched.is_some() => says(SEARCHED),
                _ if self.later => Waits {
                    then,
                    ..says("Waiting for its result check")
                },
                _ => says("Lands when checks pass"),
            },
        }
    }
}
