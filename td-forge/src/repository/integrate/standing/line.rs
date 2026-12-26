//! The line of branches that are checked and land by themselves
//! (DESIGN.md, "The line").
use super::*;

/// Where a branch with a standing approval stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum Place {
    /// In the line, the first being 1.
    Nth(u64),
    /// Kept out by the owner.
    Held,
    Out,
}

impl std::fmt::Display for Place {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Nth(n) => write!(f, "{n}"),
            Self::Held => f.write_str("held"),
            Self::Out => f.write_str("-"),
        }
    }
}

/// A review that comes in minutes and may ask to wait.
pub(in super::super) fn awaited(review: Progress) -> bool {
    matches!(review, Progress::Wanted | Progress::Reviewing)
}

impl Mark {
    /// Whether the candidate may be checked in order to land by itself.
    pub(in super::super) fn may(&self) -> bool {
        self.ticket.is_some() && !self.consent.held && !self.gate.holds() && !self.reviewing()
    }

    pub(in super::super) fn reviewing(&self) -> bool {
        awaited(self.review)
    }

    fn stands(&self) -> bool {
        self.may()
            && !self.given_up
            && !self.waits.as_ref().is_some_and(Main::failed)
            && self.pending()
    }

    /// Neither failed, decided nor stale: on main, or on a PR below.
    pub(super) fn pending(&self) -> bool {
        matches!(
            self.state,
            "unchecked" | "running" | "canceled" | "await-record" | "pass" | "stacked"
        )
    }
}

/// Give each branch its place: the marks are in the line's order, but for
/// one below another that may stand, which comes just before it.
pub(super) fn order(marks: &mut [Mark]) {
    for at in 0..marks.len() {
        for _ in 0..stack::MOST {
            let upper = marks.get(at).filter(|m| m.stands());
            let below = upper.and_then(|m| m.below);
            let after = marks.get(at..).unwrap_or_default();
            let Some(n) = after
                .iter()
                .position(|m| below.is_some() && m.ticket == below)
            else {
                break;
            };
            if let Some(some) = marks.get_mut(at..=at + n) {
                some.rotate_right(1);
            }
        }
    }
    let mut last = 0;
    for at in 0..marks.len() {
        let Some((before, [mark, ..])) = marks.split_at_mut_checked(at) else {
            break;
        };
        let nth = |m: &Mark| matches!(m.place, Place::Nth(_));
        let below = |b| before.iter().any(|m| m.ticket == Some(b) && nth(m));
        mark.place = if mark.consent.held {
            Place::Held
        } else if mark.stands() && mark.below.is_none_or(below) {
            last += 1;
            Place::Nth(last)
        } else {
            Place::Out
        };
    }
}

/// Every standing approval with its branch's current candidate, in the
/// order of the line.
pub(in super::super) fn line(
    admission: &impl Reservations,
    db: &mut Db<'_>,
) -> Result<Vec<Mark>, Failure> {
    let mut list = Vec::new();
    for consent in all(admission, db)? {
        let mut ticket = None;
        db.query(
            "prepared_ticket",
            &[Arg::Value(Text(&consent.topic))],
            |r| {
                ticket = Some(bytes::<32>(&r, 0)?);
                Ok(())
            },
        )?;
        let mark = match ticket {
            None => Mark::unprepared(consent),
            Some(ticket) => {
                let gate = opinion::gate(db, &ticket)?;
                Mark::load(db, consent, &ticket, gate)?
            }
        };
        td_alloc::push_in(admission, &mut list, mark).map_err(|_| refs::Error::Allocation)?;
    }
    order(&mut list);
    Ok(list)
}

/// Keep a branch out of the line.
pub(in super::super) fn hold(path: &Path, id: &[u8; 32]) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let epoch = db.ready.store_epoch;
        let args = [Arg::Value(Bytes(id)), Arg::Value(Bytes(&epoch))];
        apply(db, "hold_consent", &args)
    })
}

/// Let a branch on hold back in, on the candidate the owner looked at. With
/// none only their own hold ends.
pub(in super::super) fn release(
    admission: &impl Reservations,
    path: &Path,
    id: &[u8; 32],
    seen: Option<&[u8; 32]>,
) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let all = db.snapshot(|db| all(admission, db))?;
        let held = all.iter().find(|c| c.id == *id && c.held);
        let held = held.ok_or(refs::Error::Stale)?;
        let epoch = db.ready.store_epoch;
        let args = [
            Arg::Value(Bytes(id)),
            Arg::Value(Bytes(&epoch)),
            Arg::Value(Bytes(seen.unwrap_or(&held.seen))),
        ];
        apply(db, "release_consent", &args)
    })
}

pub(in super::super) fn front(path: &Path, id: &[u8; 32]) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let epoch = db.ready.store_epoch;
        // After the last move, whatever the clock says.
        let mut at_ms = checks::timestamp_ms();
        db.query("standing", &[], |r| {
            at_ms = at_ms.max(super::super::number(&r, 9)?.saturating_add(1));
            Ok(())
        })?;
        let args = [
            Arg::Value(Bytes(id)),
            Arg::Value(Bytes(&epoch)),
            Arg::Value(Uint(at_ms)),
        ];
        apply(db, "front_consent", &args)
    })
}
