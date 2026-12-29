//! The pushes in the line, whose next step is a check or the landing, as the
//! forge tells a worker and the worker its td-builder: DESIGN.md, "What a
//! machine reports".
use super::*;
use standing::Place;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Less than a pipe holds, so that who waits for the end of the transport
/// before reading stops nobody, and than Linux allows a variable.
pub(super) const LIMIT: usize = 48 * 1024;
/// The last line. Without it an answer was cut.
const END: &str = "end\n";
/// How long what the forge said counts: like the report it answers.
const FRESH: Duration = machine::FRESH;

/// Writes `COMMIT BRANCH` for each push in the line, the first first, and
/// leaves out those at its end that have no room.
pub(super) fn write(
    admission: &impl Reservations,
    path: &Path,
    mut out: impl Write,
) -> Result<(), Failure> {
    let queue = queue::select(admission, path, queue::View::Blockers)?;
    let mut room = LIMIT.saturating_sub(END.len());
    if !queue.items.is_empty() {
        for mark in standing::marks(admission, path, &queue.items)?.1 {
            let item = queue.items.iter().find(|i| i.name == mark.consent.topic);
            // A candidate may have only the first commits of a push.
            let item = item.filter(|i| i.prepared.as_ref().is_some_and(|p| p.through == i.tip));
            let (Some(item), Place::Nth(_)) = (item, mark.place) else {
                continue;
            };
            let mut line = [0; 320];
            let line = format_into(&mut line, format_args!("{} {}\n", item.tip, item.name))
                .map_err(|_| invalid())?;
            let Some(left) = room.checked_sub(line.len()) else {
                break;
            };
            room = left;
            out.write_all(line.as_bytes())?;
        }
    }
    out.write_all(END.as_bytes())?;
    Ok(out.flush()?)
}

/// The lines of a whole answer, all as they should be.
fn lines(answer: &str) -> Option<&str> {
    let lines = answer.strip_suffix(END)?;
    let whole = lines.is_empty() || lines.ends_with('\n');
    let good = lines.split_terminator('\n').all(|line| {
        line.split_once(' ').is_some_and(|(id, name)| {
            restart::commit(id).is_some() && td_git::refs::valid_branch(name)
        })
    });
    (whole && good).then_some(lines)
}

/// What the forge last said to this worker.
pub(super) struct Heard(Mutex<Kept>);

struct Kept {
    /// When it came, if it counts at all.
    at: Option<Instant>,
    len: usize,
    lines: [u8; LIMIT],
}

impl Heard {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(Kept {
            at: None,
            len: 0,
            lines: [0; LIMIT],
        }))
    }

    /// Takes an answer in place of the last. One that is not whole, or that
    /// a forge from before it leaves out, is none.
    pub(super) fn take(&self, answer: Option<&str>, at: Instant) {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        kept.at = None;
        let lines = answer.and_then(lines).unwrap_or_default();
        if let Some(room) = kept.lines.get_mut(..lines.len()) {
            room.copy_from_slice(lines.as_bytes());
            (kept.at, kept.len) = (Some(at), lines.len());
        }
    }

    /// The lines, if there are any and they still count.
    pub(super) fn lines<'a>(&self, now: Instant, buf: &'a mut [u8; LIMIT]) -> Option<&'a str> {
        let kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if kept.len == 0 || now.saturating_duration_since(kept.at?) > FRESH {
            return None;
        }
        let lines = buf.get_mut(..kept.len)?;
        lines.copy_from_slice(kept.lines.get(..kept.len)?);
        std::str::from_utf8(lines).ok()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_a_whole_and_recent_answer_counts() {
        let one = format!("{} refs/heads/work/a\n", "a1".repeat(20));
        let two = format!("{one}{} refs/heads/b\n", "0b".repeat(20));
        let now = Instant::now();
        let hear = |answer: &str, later| {
            let heard = Heard::new();
            heard.take(Some(answer), now);
            let mut buf = [0; LIMIT];
            let lines = heard.lines(now + Duration::from_secs(later), &mut buf);
            lines.map(str::to_owned)
        };
        let whole = format!("{two}end\n");
        assert_eq!(hear(&whole, 0), Some(two.clone()));
        assert_eq!(hear(&whole, 180), Some(two.clone()));
        assert_eq!(hear(&whole, 181), None);
        assert_eq!(hear("end\n", 0), None);
        for cut in 0..whole.len() {
            assert_eq!(hear(whole.get(..cut).unwrap(), 0), None, "{cut}");
        }
        for bad in [
            "a1 refs/heads/work/a".to_owned(),
            format!("{} refs/heads/work/a", "A1".repeat(20)),
            format!("{} work/a", "a1".repeat(20)),
            format!("{} refs/heads/../a", "a1".repeat(20)),
            format!("{} refs/heads/a b", "a1".repeat(20)),
            format!("{}", "a1".repeat(20)),
            String::new(),
        ] {
            assert_eq!(hear(&format!("{one}{bad}\nend\n"), 0), None, "{bad}");
        }
        // The longest that is kept, and one that is longer.
        let name = |len| format!("{} refs/heads/{}\n", "a1".repeat(20), "n".repeat(len));
        let many = name(100).repeat(LIMIT / name(100).len() - 1);
        let full = many.clone() + &name(LIMIT - many.len() - name(0).len() - END.len());
        assert_eq!(full.len() + END.len(), LIMIT);
        assert_eq!(hear(&format!("{full}end\n"), 0), Some(full.clone()));
        assert_eq!(hear(&format!("{full}{one}end\n"), 0), None);
        // The next answer counts, whatever it is.
        let heard = Heard::new();
        assert_eq!(heard.lines(now, &mut [0; LIMIT]), None);
        heard.take(Some(&whole), now);
        heard.take(None, now);
        assert_eq!(heard.lines(now, &mut [0; LIMIT]), None);
    }
}
