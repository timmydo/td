//! The switch in protected main that lets anything land by itself
//! (DESIGN.md, "Landing policy").
use super::*;
use td_git::object::Mode;
use td_git::pack;

pub(in crate::repository::integrate) const NAME: &str = "auto-land.policy";
const HEADER: &str = "auto-land 1";
/// Agents' PRs that touch nothing kept count as approved.
const AGENTS: &str = "approve-agents";
const KEEP: &str = "keep ";
const MAX_BYTES: usize = 64 << 10;

/// Whether a main lets anything land by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::repository::integrate) enum State {
    Valid,
    Missing,
    /// The line that is wrong, 0 for the file as a whole.
    Malformed(usize),
}

/// A kept path as main's tree spells it: a file, or with a `/` at its end
/// all of a directory.
fn path(name: &str) -> bool {
    name.trim() == name
        && !name.contains(char::is_control)
        && name
            .strip_suffix('/')
            .unwrap_or(name)
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

fn parse(bytes: &[u8]) -> State {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) if text.len() <= MAX_BYTES => text,
        _ => return State::Malformed(0),
    };
    let (mut header, mut agents, mut count) = (false, false, 0);
    for line in text.split_terminator('\n') {
        count += 1;
        if line.is_empty() || line.starts_with('#') || line.strip_prefix(KEEP).is_some_and(path) {
            continue;
        }
        let once = match line {
            HEADER => &mut header,
            AGENTS => &mut agents,
            _ => return State::Malformed(count),
        };
        if std::mem::replace(once, true) {
            return State::Malformed(count);
        }
    }
    // A file cut short is not one.
    if header && text.ends_with('\n') {
        State::Valid
    } else {
        State::Malformed(count)
    }
}

/// What a valid policy says of the PRs that agents push.
pub(in crate::repository::integrate) struct Rules {
    /// The file they are from.
    pub(super) id: Id,
    /// Main's commit that has it.
    pub(super) main: Id,
    text: Vec<u8>,
}

impl Rules {
    fn lines(&self) -> impl Iterator<Item = &str> {
        std::str::from_utf8(&self.text).unwrap_or_default().lines()
    }

    /// Whether the policy approves them where they touch nothing kept.
    pub(super) fn agents(&self) -> bool {
        self.lines().any(|line| line == AGENTS)
    }

    /// The entry that keeps a path for the owner. This file is always one.
    pub(in crate::repository::integrate) fn keeps(&self, path: &[u8]) -> Option<&str> {
        let own = std::iter::once(NAME).filter(|name| path == name.as_bytes());
        let kept = self.lines().filter_map(|line| line.strip_prefix(KEEP));
        own.chain(kept.filter(|entry| match entry.strip_suffix('/') {
            None => path == entry.as_bytes(),
            // The directory, or whatever has taken its place.
            Some(dir) => {
                let rest = path.strip_prefix(dir.as_bytes());
                rest.is_some_and(|rest| matches!(rest.first(), None | Some(b'/')))
            }
        }))
        .next()
    }
}

/// Read the policy at the root of the reader's tip. Anything but a
/// regular file there is no policy.
pub(in crate::repository::integrate) fn state<A: Reservations>(
    main: &mut Reader<'_, A>,
) -> Result<State, Failure> {
    Ok(file(main)?.0)
}

/// What the file is, with its ID and text if it is valid.
type Found = (State, Option<(Id, Vec<u8>)>);

fn file<A: Reservations>(main: &mut Reader<'_, A>) -> Result<Found, Failure> {
    let mut id = None;
    main.visit_tree(None, |entry| {
        if entry.name == NAME.as_bytes() && entry.mode == Mode::File {
            id = Some(entry.id);
        }
        Ok::<_, pack::Error>(())
    })?;
    let Some(id) = id else {
        return Ok((State::Missing, None));
    };
    let text = main.read_blob(id)?;
    Ok(match parse(&text) {
        State::Valid => (State::Valid, Some((id, text))),
        state => (state, None),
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
        Ok(self.file(admission)?.0)
    }

    fn file(&self, admission: &impl Reservations) -> Result<(State, Option<Rules>), Failure> {
        let mut buf = [0; 64];
        let spelling = schedule::hex(&mut buf, self.head.id)?;
        let tip = td_git::Tip::from_ref(self.format, spelling, MAIN).ok_or_else(invalid)?;
        let main = self.head.id;
        let (state, found) = self.objects.inspect(admission, &self.head, tip, file)?;
        Ok((state, found.map(|(id, text)| Rules { id, main, text })))
    }
}

fn main_tip(admission: &impl Reservations, path: &Path) -> Result<Tip, Failure> {
    connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| Tip::read(admission, db, objects))
    })
}

/// What it says of agents' PRs, if it is valid.
pub(super) fn rules(admission: &impl Reservations, path: &Path) -> Result<Option<Rules>, Failure> {
    Ok(main_tip(admission, path)?.file(admission)?.1)
}

/// What the policy at the root of the reader's tip, main's commit `main`,
/// says, if it is valid.
pub(in crate::repository::integrate) fn rules_at<A: Reservations>(
    reader: &mut Reader<'_, A>,
    main: Id,
) -> Result<Option<Rules>, Failure> {
    let found = file(reader)?.1;
    Ok(found.map(|(id, text)| Rules { id, main, text }))
}

/// What protected main's policy says now.
pub(in crate::repository::integrate) fn of_main(
    admission: &impl Reservations,
    path: &Path,
) -> Result<State, Failure> {
    main_tip(admission, path)?.policy(admission)
}

/// `landing-policy REPO`.
pub(super) fn show(
    admission: &impl Reservations,
    path: &Path,
    mut out: impl Write,
) -> Result<(), Failure> {
    match main_tip(admission, path)?.file(admission)? {
        (_, Some(rules)) if rules.agents() => writeln!(out, "valid approve-agents")?,
        (State::Valid, _) => writeln!(out, "valid owner-approves")?,
        (State::Missing, _) => writeln!(out, "missing")?,
        (State::Malformed(line), _) => writeln!(out, "malformed {line}")?,
    }
    Ok(out.flush()?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    impl Rules {
        pub(in super::super) fn of(text: &str) -> Self {
            assert_eq!(parse(text.as_bytes()), State::Valid);
            Self {
                id: Id::Sha1([0; 20]),
                main: Id::Sha1([0; 20]),
                text: text.as_bytes().to_vec(),
            }
        }
    }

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
            (
                "auto-land 1\napprove-agents\nkeep a\nkeep b/c/\n",
                State::Valid,
            ),
            ("keep a b\nkeep a b\nauto-land 1\n", State::Valid),
            ("approve-agents\n", State::Malformed(1)),
            (
                "auto-land 1\napprove-agents\napprove-agents\n",
                State::Malformed(3),
            ),
            ("auto-land 1\napprove-agent\n", State::Malformed(2)),
            ("auto-land 1\nkeep\n", State::Malformed(2)),
            ("auto-land 1\nkeep \n", State::Malformed(2)),
            ("auto-land 1\nkeep  a\n", State::Malformed(2)),
            ("auto-land 1\nkeep a \n", State::Malformed(2)),
            ("auto-land 1\nkeep a\r\n", State::Malformed(2)),
            ("auto-land 1\nkeep a\tb\n", State::Malformed(2)),
            ("auto-land 1\nkeep /\n", State::Malformed(2)),
            ("auto-land 1\nkeep /a\n", State::Malformed(2)),
            ("auto-land 1\nkeep a//\n", State::Malformed(2)),
            ("auto-land 1\nkeep a//b\n", State::Malformed(2)),
            ("auto-land 1\nkeep ./a\n", State::Malformed(2)),
            ("auto-land 1\nkeep a/../b\n", State::Malformed(2)),
        ] {
            assert_eq!(parse(text.as_bytes()), is, "{text:?}");
        }
        assert_eq!(parse(b"auto-land 1\n# \xff\n"), State::Malformed(0));
        let long = format!("auto-land 1\n#{}\n", "x".repeat(MAX_BYTES));
        assert_eq!(parse(long.as_bytes()), State::Malformed(0));
    }

    #[test]
    fn a_kept_path_is_a_file_or_all_of_a_directory() {
        let list =
            Rules::of("auto-land 1\napprove-agents\nkeep AGENTS.md\nkeep td-a/\nkeep b/c.rs\n");
        assert!(list.agents());
        for (path, by) in [
            ("AGENTS.md", Some("AGENTS.md")),
            ("AGENTS.md.old", None),
            ("x/AGENTS.md", None),
            ("agents.md", None),
            ("td-a/src/main.rs", Some("td-a/")),
            // A link that takes its place, or a submodule.
            ("td-a", Some("td-a/")),
            ("td-ab/x", None),
            ("x/td-a/y", None),
            ("b/c.rs", Some("b/c.rs")),
            ("b/d.rs", None),
            (NAME, Some(NAME)),
        ] {
            assert_eq!(list.keeps(path.as_bytes()), by, "{path}");
        }
        assert_eq!(list.keeps(b"td-a/\xff"), Some("td-a/"));
        // This file is kept, listed or not, and a comment lists nothing.
        let none = Rules::of("auto-land 1\n#approve-agents\n#keep a\n");
        assert!(!none.agents());
        assert_eq!(none.keeps(NAME.as_bytes()), Some(NAME));
        assert_eq!(none.keeps(b"a"), None);
    }

    #[test]
    fn td_s_own_policy_is_valid() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let data = std::fs::read(root.join(NAME)).unwrap();
        assert_eq!(parse(&data), State::Valid);
    }
}
