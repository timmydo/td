//! The switch in protected main that lets anything land by itself
//! (DESIGN.md, "Landing policy").
use super::*;
use td_git::object::Mode;
use td_git::pack;

pub(in crate::repository::integrate) const NAME: &str = "auto-land.policy";
const HEADER: &str = "auto-land 1";
const MAX_BYTES: usize = 64 << 10;

/// Whether a main lets anything land by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::repository::integrate) enum State {
    Valid,
    Missing,
    /// The line that is wrong, 0 for the file as a whole.
    Malformed(usize),
}

fn parse(bytes: &[u8]) -> State {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) if text.len() <= MAX_BYTES => text,
        _ => return State::Malformed(0),
    };
    let (mut header, mut count) = (false, 0);
    for line in text.split_terminator('\n') {
        count += 1;
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if header || line != HEADER {
            return State::Malformed(count);
        }
        header = true;
    }
    // A file cut short is not one.
    if header && text.ends_with('\n') {
        State::Valid
    } else {
        State::Malformed(count)
    }
}

/// Read the policy at the root of the reader's tip. Anything but a
/// regular file there is no policy.
pub(in crate::repository::integrate) fn state<A: Reservations>(
    main: &mut Reader<'_, A>,
) -> Result<State, Failure> {
    let mut id = None;
    main.visit_tree(None, |entry| {
        if entry.name == NAME.as_bytes() && entry.mode == Mode::File {
            id = Some(entry.id);
        }
        Ok::<_, pack::Error>(())
    })?;
    Ok(match id {
        Some(id) => parse(&main.read_blob(id)?),
        None => State::Missing,
    })
}

/// Protected main as one snapshot of the store has it.
pub(in crate::repository::integrate) struct Tip {
    objects: Objects,
    format: Format,
    head: Head,
}

impl Tip {
    pub(in crate::repository::integrate) fn read(
        admission: &impl Reservations,
        db: &mut Db<'_>,
        objects: Objects,
    ) -> Result<Self, Failure> {
        let (format, _) = current(db)?;
        let head = branch(admission, db, format, MAIN)?.ok_or(Failure::MissingBranch)?;
        Ok(Self {
            objects,
            format,
            head,
        })
    }

    /// What its policy says. No snapshot need be open for it.
    pub(in crate::repository::integrate) fn policy(
        &self,
        admission: &impl Reservations,
    ) -> Result<State, Failure> {
        let mut buf = [0; 64];
        let spelling = schedule::hex(&mut buf, self.head.id)?;
        let tip = td_git::Tip::from_ref(self.format, spelling, MAIN).ok_or_else(invalid)?;
        self.objects
            .inspect(admission, &self.head, tip, |reader| state(reader))
    }
}

/// What protected main's policy says now.
pub(in crate::repository::integrate) fn of_main(
    admission: &impl Reservations,
    path: &Path,
) -> Result<State, Failure> {
    let main = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| Tip::read(admission, db, objects))
    })?;
    main.policy(admission)
}

/// `landing-policy REPO`.
pub(super) fn show(
    admission: &impl Reservations,
    path: &Path,
    mut out: impl Write,
) -> Result<(), Failure> {
    match of_main(admission, path)? {
        State::Valid => writeln!(out, "valid")?,
        State::Missing => writeln!(out, "missing")?,
        State::Malformed(line) => writeln!(out, "malformed {line}")?,
    }
    Ok(out.flush()?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_grammar_is_a_policy() {
        for (text, is) in [
            ("auto-land 1\n", State::Valid),
            ("# why\n\nauto-land 1\n# more\n\n", State::Valid),
            ("", State::Malformed(0)),
            ("# why\n", State::Malformed(1)),
            ("auto-land 2\n", State::Malformed(1)),
            (" auto-land 1\n", State::Malformed(1)),
            ("auto-land 1\r\n", State::Malformed(1)),
            ("auto-land 1\nauto-land 1\n", State::Malformed(2)),
            ("auto-land 1\n\nlines 200\n", State::Malformed(3)),
            // The last line may be cut short.
            ("auto-land 1", State::Malformed(1)),
            ("auto-land 1\n# why", State::Malformed(2)),
        ] {
            assert_eq!(parse(text.as_bytes()), is, "{text:?}");
        }
        assert_eq!(parse(b"auto-land 1\n# \xff\n"), State::Malformed(0));
        let long = format!("auto-land 1\n#{}\n", "x".repeat(MAX_BYTES));
        assert_eq!(parse(long.as_bytes()), State::Malformed(0));
    }

    #[test]
    fn td_s_own_policy_is_valid() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let data = std::fs::read(root.join(NAME)).unwrap();
        assert_eq!(parse(&data), State::Valid);
    }
}
