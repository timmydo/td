//! What a review found that the owner accepted a push despite, filed as an
//! issue once that landed (DESIGN.md, "Accepting a push despite its review").
use super::forward::{title, Short, Text, COMMIT, LEAD};
use super::*;
use crate::repository::issues::{self as store, Draft};
use opinion::remarks::{self, Remark};

/// Who files them. No person or agent has this name.
const ACTOR: &str = "td-forge";
/// What the owner's reason may take of the issue's text, so that the findings
/// have the most of it.
const REASON: usize = 1024;

struct Landed {
    ticket: [u8; 32],
    revision: u64,
    topic: String,
    result: Id,
}

/// File those of every landing that still has them to file. One that cannot be
/// filed is marked so and holds up neither the landings nor the others.
pub(in super::super::super) fn file(
    admission: &impl Reservations,
    path: &Path,
    out: &mut impl Write,
) {
    let started = std::time::Instant::now();
    if let Err(e) = file_all(admission, path, out) {
        // The next pass tries again.
        log(Some("findings of an accepted push"), started, &e);
    }
}

fn file_all(
    admission: &impl Reservations,
    path: &Path,
    out: &mut impl Write,
) -> Result<(), Failure> {
    let mut list = Vec::new();
    connect(|db| {
        let (format, _) = current(db)?;
        db.query("unsettled", &[], |r| {
            let landed = Landed {
                ticket: bytes(&r, 0)?,
                revision: number(&r, 1)?,
                topic: td_alloc::string_in(admission, text(&r, 2)?)
                    .map_err(|_| refs::Error::Allocation)?,
                result: opinion::id(format, &r, 3)?,
            };
            td_alloc::push_in(admission, &mut list, landed).map_err(|_| refs::Error::Allocation)?;
            Ok(())
        })
    })?;
    for landed in &list {
        let topic = store::short(&landed.topic);
        let done = describe(admission, path, landed).and_then(|text| {
            let mut buf = [0; store::MAX_TITLE];
            let words = td_alloc::format_in(
                admission,
                format_args!("Review findings accepted with {topic}"),
            )
            .map_err(|_| refs::Error::Allocation)?;
            let len = title(&words, &mut buf)?;
            let title = buf.get(..len).ok_or_else(invalid)?;
            let title = std::str::from_utf8(title).map_err(|_| invalid())?;
            let text = std::str::from_utf8(&text).map_err(|_| invalid())?;
            store::file_findings(&landed.ticket, &Draft::new(title, text)?, ACTOR)
        });
        match done {
            Ok(number) => writeln!(out, "findings {number} {topic}")?,
            // Another pass was here first.
            Err(Failure::Refs(refs::Error::Stale)) => {}
            Err(e) if by_name::unanswered(&e) || matches!(e, Failure::Uncertain(_)) => {
                return Err(e)
            }
            Err(e) => {
                let args = [
                    Arg::Value(Bytes(&landed.ticket)),
                    Arg::Value(Value::Bool(false)),
                ];
                match connect(|db| apply(db, "settle_findings", &args)) {
                    Err(Failure::Refs(refs::Error::Stale)) => continue,
                    done => done?,
                }
                write!(out, "findings of {topic} not filed: ")?;
                crate::report(&e, out)?;
            }
        }
        out.flush()?;
    }
    Ok(())
}

/// The issue's text: which landing it is about, as "Fix forward" has it, why
/// the owner accepted that, and as much of the findings as fits.
fn describe(
    admission: &impl Reservations,
    path: &Path,
    landed: &Landed,
) -> Result<Vec<u8>, Failure> {
    let (objects, reviews, said) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let reviews = opinion::read(admission, db, landed.revision)?;
            let said = remarks::acceptance(db, landed.revision)?;
            Ok((objects, reviews, said))
        })
    })?;
    let mut text = Text {
        admission,
        out: Vec::new(),
    };
    let mut buf = [0; 16];
    let commit =
        format_into(&mut buf, format_args!("{}", Short(landed.result))).map_err(|_| invalid())?;
    let topic = store::short(&landed.topic);
    text.add(&[LEAD, topic, COMMIT, commit])?;
    if let Some(said) = &said {
        text.add(&["\n\nThe owner accepted it despite its review: "])?;
        reason(&mut text, &objects, said)?;
    }
    let mut buf = [0; 512];
    let cut = format_into(
        &mut buf,
        format_args!(
            "\n\n(Cut here. `reviews {topic}` and the PR's decision history have the rest.)"
        ),
    )
    .map_err(|_| invalid())?;
    let whole = store::MAX_DESCRIPTION;
    let waits = |r: &&Review| r.latest && r.verdict == opinion::Verdict::Wait;
    for review in reviews.iter().filter(waits) {
        text.add(&[
            "\n\nFindings of ",
            review.reviewer.as_str(),
            " (",
            review.model.as_str(),
            ", ",
            review.effort.as_str(),
            "):\n\n",
        ])?;
        let data = review.load(admission, &objects)?;
        let found = std::str::from_utf8(&data).map_err(|_| invalid())?;
        let found = opinion::parts(found).map_or(found, |(_, findings)| findings);
        // One byte more than there is room for shows that it does not fit.
        clean(&mut text, found.trim_end(), whole + 1)?;
        if text.out.len() > whole {
            break;
        }
    }
    if text.out.len() > whole {
        shorten(&mut text.out, whole.saturating_sub(cut.len()));
        text.add(&[cut])?;
    }
    Ok(text.out)
}

fn reason<A: Reservations>(
    text: &mut Text<'_, A>,
    objects: &Objects,
    said: &Remark,
) -> Result<(), Failure> {
    let data = said.load(text.admission, objects)?;
    within(
        text,
        std::str::from_utf8(&data).map_err(|_| invalid())?.trim(),
        REASON,
    )
}

/// Add what an issue takes of a text, in at most `room` bytes with the mark
/// of a cut.
fn within<A: Reservations>(text: &mut Text<'_, A>, said: &str, room: usize) -> Result<(), Failure> {
    const CUT: &str = "…";
    let end = text.out.len().saturating_add(room);
    clean(text, said, end.saturating_add(1))?;
    if text.out.len() > end {
        shorten(&mut text.out, end.saturating_sub(CUT.len()));
        text.add(&[CUT])?;
    }
    Ok(())
}

/// Add what an issue takes of a text, until there are `end` bytes or a few
/// more.
fn clean<A: Reservations>(text: &mut Text<'_, A>, said: &str, end: usize) -> Result<(), Failure> {
    let mut buf = [0; 4];
    for c in said.chars().filter(|c| *c != '\r') {
        if text.out.len() >= end {
            break;
        }
        let one = &*c.encode_utf8(&mut buf);
        match store::plain(one, true) {
            Ok(()) => text.add(&[one])?,
            Err(_) => text.add(&["\u{fffd}"])?,
        }
    }
    Ok(())
}

/// Cut a text to at most `len` bytes, not within a character.
fn shorten(text: &mut Vec<u8>, len: usize) {
    let part = text.get(..len).unwrap_or(text);
    let end = std::str::from_utf8(part).map_or_else(|e| e.valid_up_to(), str::len);
    text.truncate(end);
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn an_issue_takes_what_a_review_said() {
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut text = Text {
            admission: &admission,
            out: Vec::new(),
        };
        clean(&mut text, "a\r\n\tb\u{202e}\u{1b}é", 100)
            .ok()
            .unwrap();
        assert_eq!(text.out, "a\n\tb\u{fffd}\u{fffd}é".as_bytes());
        assert!(store::plain(std::str::from_utf8(&text.out).unwrap(), true).is_ok());
        clean(&mut text, &"é".repeat(100), 20).ok().unwrap();
        shorten(&mut text.out, 19);
        assert_eq!(text.out.len(), 18);
        assert!(std::str::from_utf8(&text.out).is_ok());
    }

    #[test]
    fn a_reason_has_its_room_and_no_more() {
        let admission = td_alloc::Alloc::UNLIMITED;
        let long = "é".repeat(REASON);
        for (said, len, cut) in [
            (long.get(..REASON).unwrap(), REASON, false),
            (long.get(..REASON + 2).unwrap(), REASON - 1, true),
            (&*"a".repeat(REASON + 1), REASON, true),
        ] {
            let mut text = Text {
                admission: &admission,
                out: b"before".to_vec(),
            };
            within(&mut text, said, REASON).ok().unwrap();
            let added = std::str::from_utf8(&text.out).unwrap();
            let added = added.strip_prefix("before").unwrap();
            assert_eq!((added.len(), added.ends_with('…')), (len, cut));
        }
    }
}
