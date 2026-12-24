//! The line of branches that are checked and land by themselves
//! (DESIGN.md, "The line").
use super::*;

// How long the line waits for a branch to be weighed.
const WEIGHED_MS: u64 = 120_000;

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
pub(super) fn awaited(review: Progress) -> bool {
    matches!(review, Progress::Wanted | Progress::Reviewing)
}

impl Mark {
    /// Whether the candidate may be checked in order to land by itself.
    pub(in super::super) fn may(&self) -> bool {
        self.minor() && self.free()
    }

    /// Whether the landing pass is about to weigh the candidate, which it
    /// does seconds after an approval or a new main. If it does not, the
    /// others go on without it.
    pub(in super::super) fn fresh(&self, prepared: &queue::Prepared, now_ms: u64) -> bool {
        self.weight.is_none()
            && self.ticket == Some(prepared.ticket)
            && self.free()
            && !self.given_up
            && self.pending()
            && recent(self.consent.at_ms, prepared.prepared_ms, now_ms)
    }

    fn free(&self) -> bool {
        !self.consent.held && !self.gate.holds() && !self.reviewing()
    }

    pub(in super::super) fn reviewing(&self) -> bool {
        awaited(self.review)
    }

    fn stands(&self) -> bool {
        // The very candidate approved is not compared yet, but will be minor.
        (self.minor() || (self.same && self.weight.is_none()))
            && self.free()
            && !self.given_up
            && !self.waits.as_ref().is_some_and(Main::failed)
            && self.pending()
    }

    /// Neither failed, decided nor stale.
    fn pending(&self) -> bool {
        matches!(
            self.state,
            "unchecked" | "running" | "canceled" | "await-record" | "pass"
        )
    }
}

/// Whether the later of the approval and the preparation is that recent.
fn recent(at_ms: u64, prepared_ms: u64, now_ms: u64) -> bool {
    let since = now_ms.checked_sub(at_ms.max(prepared_ms));
    since.is_some_and(|ms| ms < WEIGHED_MS)
}

/// Give each branch its place. They are in order already.
pub(super) fn number(marks: &mut [Mark]) {
    let mut last = 0;
    for mark in marks {
        mark.place = if mark.consent.held {
            Place::Held
        } else if mark.stands() {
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
                let gate = opinion::gate(admission, db, &ticket)?;
                Mark::load(admission, db, consent, &ticket, gate)?
            }
        };
        td_alloc::push_in(admission, &mut list, mark).map_err(|_| refs::Error::Allocation)?;
    }
    number(&mut list);
    Ok(list)
}

/// Keep a branch out of the line, or let it back in.
pub(in super::super) fn hold(path: &Path, id: &[u8; 32], held: bool) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let epoch = db.ready.store_epoch;
        let args = [
            Arg::Value(Bytes(id)),
            Arg::Value(Bytes(&epoch)),
            Arg::Value(Value::Bool(held)),
        ];
        apply(db, "hold_consent", &args)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_branch_never_weighed_is_not_waited_for() {
        let (old, new) = (5, 5 + WEIGHED_MS);
        for (at, prepared) in [(old, new), (new, old)] {
            assert!(recent(at, prepared, new));
            assert!(recent(at, prepared, new + WEIGHED_MS - 1));
            assert!(!recent(at, prepared, new + WEIGHED_MS));
            // The clock went back.
            assert!(!recent(at, prepared, new - 1));
        }
    }
}
