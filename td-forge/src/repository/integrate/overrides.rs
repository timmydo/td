//! The owner's exception to the check requirement for one candidate.
use super::*;

pub(super) const REASON: usize = 200;
/// The CLI and SSH operator's actor, as for builder edits.
pub(super) const CLI_ACTOR: &str = "operator";

/// A reason is one nonblank line of printable text.
pub(super) fn reason(s: &str) -> Result<&str, Failure> {
    ssh::task::note(s, REASON)
}

/// The words of a CLI reason, joined by single spaces as SSH split them.
pub(super) fn joined(
    words: impl Iterator<Item = OsString>,
    buf: &mut [u8; REASON],
) -> Result<&str, Failure> {
    let mut len: usize = 0;
    for (i, word) in words.enumerate() {
        let word = arg(&word)?;
        let space: &[u8] = if i == 0 { b"" } else { b" " };
        for part in [space, word.as_bytes()] {
            let end = len.checked_add(part.len()).ok_or(Failure::Usage)?;
            buf.get_mut(len..end)
                .ok_or(Failure::Usage)?
                .copy_from_slice(part);
            len = end;
        }
    }
    let text =
        std::str::from_utf8(buf.get(..len).ok_or(Failure::Usage)?).map_err(|_| Failure::Usage)?;
    reason(text)
}

pub(super) fn call_args<'a>(
    ticket: &'a [u8; 32],
    epoch: &'a [u8; 16],
    result: &'a str,
    actor: &'a str,
    reason: &'a str,
    at_ms: u64,
) -> [Arg<'a>; 6] {
    [
        Arg::Value(Bytes(ticket)),
        Arg::Value(Bytes(epoch)),
        Arg::Value(Text(result)),
        Arg::Value(Text(actor)),
        Arg::Value(Text(reason)),
        Arg::Value(Uint(at_ms)),
    ]
}

pub(super) fn exists(db: &mut Db<'_>, ticket: &[u8; 32]) -> Result<bool, Failure> {
    let mut found = false;
    read(db, ticket, |_, _, _, _| {
        found = true;
        Ok(())
    })?;
    Ok(found)
}

/// Visit the recorded override: revision, actor, reason and time.
pub(super) fn read(
    db: &mut Db<'_>,
    ticket: &[u8; 32],
    mut visit: impl FnMut(u64, &str, &str, u64) -> Result<(), Failure>,
) -> Result<(), Failure> {
    db.query("check_override", &[Arg::Value(Bytes(ticket))], |r| {
        visit(number(&r, 0)?, text(&r, 1)?, text(&r, 2)?, number(&r, 3)?)
    })
}

/// `override-checks REPO TICKET RESULT REASON...`
pub(super) fn run(path: &Path, mut args: impl Iterator<Item = OsString>) -> Result<(), Failure> {
    let (Some(ticket), Some(result)) = (args.next(), args.next()) else {
        return Err(Failure::Usage);
    };
    let ticket = checks::digest(arg(&ticket)?)?;
    let result = arg(&result)?;
    if Id::from_hex(Format::Sha1, result).is_none()
        && Id::from_hex(Format::Sha256, result).is_none()
    {
        return Err(Failure::Usage);
    }
    let mut buf = [0; REASON];
    let reason = joined(args, &mut buf)?;
    waive(path, &ticket, result, reason)
}

/// Override one candidate's checks as the operator.
pub(super) fn waive(
    path: &Path,
    ticket: &[u8; 32],
    result: &str,
    reason: &str,
) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let epoch = db.ready.store_epoch;
        let args = call_args(
            ticket,
            &epoch,
            result,
            CLI_ACTOR,
            reason,
            checks::timestamp_ms(),
        );
        apply(db, "override_checks", &args)
    })
}

/// A forge wall time in milliseconds as UTC, for display. `{:#}` is one word.
pub(super) struct Utc(pub(super) u64);

impl std::fmt::Display for Utc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let seconds = self.0 / 1000;
        let (days, rest) = (seconds / 86_400, seconds % 86_400);
        // Howard Hinnant's civil_from_days, for days since 1970-01-01.
        let z = days + 719_468;
        let era = z / 146_097;
        let doe = z % 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + u64::from(month <= 2);
        // In one word for a program, `{:#}`.
        let (gap, zone) = if f.alternate() {
            ("T", "Z")
        } else {
            (" ", " UTC")
        };
        write!(
            f,
            "{year:04}-{month:02}-{day:02}{gap}{:02}:{:02}{zone}",
            rest / 3600,
            rest % 3600 / 60
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_are_bounded_printable_lines() {
        let words = |list: &[&str]| {
            let mut buf = [0; REASON];
            joined(list.iter().map(OsString::from), &mut buf).map(str::to_owned)
        };
        assert_eq!(
            words(&["already", "landed", "elsewhere"]).ok().as_deref(),
            Some("already landed elsewhere")
        );
        // SSH splits on single spaces; joining restores the text.
        assert_eq!(words(&["a", "", "b"]).ok().as_deref(), Some("a  b"));
        let longest = "x".repeat(REASON);
        assert!(words(&[&longest]).is_ok());
        assert!(words(&[&format!("{longest}x")]).is_err());
        assert!(words(&[&"x".repeat(REASON - 1), "y"]).is_err());
        for bad in [
            &[][..],
            &[""],
            &[" "],
            &["tab\there"],
            &["line\n"],
            &["\u{202e}"],
        ] {
            assert!(words(bad).is_err(), "{bad:?}");
        }
        assert!(words(&["caf\u{e9}"]).is_ok());
    }

    #[test]
    fn utc_dates() {
        assert_eq!(Utc(0).to_string(), "1970-01-01 00:00 UTC");
        assert_eq!(Utc(951_782_400_000).to_string(), "2000-02-29 00:00 UTC");
        assert_eq!(Utc(1_798_761_599_000).to_string(), "2026-12-31 23:59 UTC");
    }
}
