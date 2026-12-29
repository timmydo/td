//! The owner accepts a push that a review asks to wait with (DESIGN.md,
//! "Accepting a push despite its review").
use super::*;

/// The commands, which only the operator's key has.
pub(in crate::repository) const COMMANDS: &[&str] = &["accept-review", "unaccept-review"];
/// What any other key is told.
pub(in crate::repository) const OWNER_ONLY: Failure = Failure::Review(
    "only the owner accepts a push despite its review: on the PR's page, or with the operator's key",
);

/// The push that the owner means.
#[derive(Clone, Copy)]
pub(in super::super) struct Seen {
    pub(in super::super) revision: u64,
    /// On a page, how many reviews the push had, and the candidate shown.
    pub(in super::super) page: Option<(usize, [u8; 32])>,
}

const UNPREPARED: Failure =
    Failure::Review("the forge has not prepared it on this main; try again shortly");

/// Accept the branch's current push, which must be the one `seen` with no
/// review more, for the reason `said`.
pub(in super::super) fn accept(
    admission: &impl Reservations,
    path: &Path,
    actor: &str,
    (topic, seen): (&str, Seen),
    said: &[u8],
) -> Result<(), Failure> {
    connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        let epoch = db.ready.store_epoch;
        let mut digest = None;
        let mut races = 0;
        loop {
            let (revision, ticket, reviews, previous) = db.snapshot(|db| {
                let (format, _) = current(db)?;
                let revision = remarks::open(db, topic, Some(seen.revision))?;
                let ticket = prepared(db, topic)?.ok_or(UNPREPARED)?;
                if stack::lease(db, &ticket)?.revision != revision {
                    return Err(UNPREPARED);
                }
                let gate = gate(db, &ticket)?;
                if gate.accepted {
                    return Err(Failure::Review("it is accepted already"));
                }
                if !gate.wait {
                    return Err(Failure::Review(
                        "no review of its newest push asks for a fix",
                    ));
                }
                let reviews = read(admission, db, revision)?.len();
                if let Some((count, shown)) = seen.page {
                    let same = count == reviews
                        && covered(db, format, &shown)? == covered(db, format, &ticket)?;
                    if !same {
                        return Err(refs::Error::Stale.into());
                    }
                }
                let previous = remarks::news(db, revision)?.map_or(0, |n| n.count);
                Ok((revision, ticket, reviews, previous))
            })?;
            let kept = match digest {
                Some(digest) => digest,
                None => reports::retain(admission, objects.external(), said)?,
            };
            digest = Some(kept);
            let done = apply(
                db,
                "accept_push",
                &[
                    Arg::Value(Text(topic)),
                    Arg::Value(Uint(revision)),
                    Arg::Value(Uint(previous)),
                    Arg::Value(Bytes(&ticket)),
                    Arg::Value(Bytes(&epoch)),
                    Arg::Value(Uint(reviews as u64)),
                    Arg::Value(Text(actor)),
                    Arg::Value(Bytes(&kept)),
                    Arg::Value(Uint(said.len() as u64)),
                    Arg::Value(Uint(checks::timestamp_ms())),
                ],
            );
            match done {
                // A push, a review or a comment came first: look again.
                Err(Failure::Refs(refs::Error::Stale)) if races < remarks::RACES => races += 1,
                done => return done,
            }
        }
    })
}

/// Take that back while the push is open, `shown` if it is given.
pub(in super::super) fn take_back(
    path: &Path,
    actor: &str,
    topic: &str,
    shown: Option<u64>,
) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let mut taken = false;
        loop {
            let (revision, stands) = db.snapshot(|db| {
                let revision = remarks::open(db, topic, shown)?;
                Ok((revision, remarks::acceptance(db, revision)?.is_some()))
            })?;
            if !stands {
                return match taken {
                    true => Ok(()),
                    false => Err(Failure::Review("its newest push is not accepted")),
                };
            }
            apply(
                db,
                "unaccept_push",
                &[
                    Arg::Value(Text(topic)),
                    Arg::Value(Uint(revision)),
                    Arg::Value(Text(actor)),
                    Arg::Value(Uint(checks::timestamp_ms())),
                ],
            )?;
            taken = true;
        }
    })
}
