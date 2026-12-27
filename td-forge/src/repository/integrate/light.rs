//! The small slot beside a builder's others: it takes the checks that end
//! in seconds, so none waits behind one of an hour (DESIGN.md, "The small
//! slot").
use super::*;

/// How many answers are kept.
const MOST: usize = 256;

/// Which candidates change documents only, once looked at.
#[derive(Default)]
pub(super) struct Documents(Vec<([u8; 32], bool)>);

impl Documents {
    pub(super) fn only(
        &mut self,
        admission: &(impl Reservations + Sync),
        path: &Path,
        ticket: &[u8; 32],
    ) -> Result<bool, Failure> {
        if let Some((_, only)) = self.0.iter().find(|(known, _)| known == ticket) {
            return Ok(*only);
        }
        let only = match Ticket::load(admission, path, ticket, |_, _, _| Ok(())) {
            Ok((candidate, selected, ())) => jobs::collect(admission, |out| {
                candidate.inspect(admission, selected, "candidate-diff", out)
            })
            .map(|raw| unchecked(&raw)),
            Err(e) => Err(e),
        };
        let only = match only {
            Err(e) if jobs::fatal(&e) => return Err(e),
            // A full slot will say what is wrong with it.
            Err(_) => false,
            Ok(only) => only,
        };
        if self.0.len() >= MOST {
            self.0.clear();
        }
        td_alloc::push_in(admission, &mut self.0, (*ticket, only))
            .map_err(|_| refs::Error::Allocation)?;
        Ok(only)
    }
}

/// The path of each raw change, which is a line and a path that end in NUL,
/// or None for what is no change.
pub(super) fn paths(raw: &[u8]) -> impl Iterator<Item = Option<&[u8]>> {
    let mut words = raw.strip_suffix(b"\0").unwrap_or(raw).split(|b| *b == 0);
    std::iter::from_fn(move || {
        let change = words.next()?;
        Some(words.next().filter(|_| change.starts_with(b":")))
    })
}

/// Whether raw changes are all of documents.
fn unchecked(raw: &[u8]) -> bool {
    paths(raw).all(|path| path.is_some_and(documents::unchecked))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_other_path_makes_it_a_whole_check() {
        let raw = |paths: &[&str]| {
            let change = |p: &&str| format!(":100644 100644 aa bb M\0{p}\0");
            paths.iter().map(change).collect::<String>().into_bytes()
        };
        for (paths, only) in [
            (&["a.md"][..], true),
            (&["td-forge/DESIGN.md", ".gitignore", "unsafe/y.md"], true),
            (&["x/y.md"], false),
            (&["a.md", "a.rs"], false),
            (&["a.rs", "a.md"], false),
            (&[concat!("td-profiler", "/DESIGN.md")], false),
            (&["net/RELEASES.md"], false),
            (&["x/.gitignore"], false),
            (&["a.md/x"], false),
        ] {
            assert_eq!(unchecked(&raw(paths)), only, "{paths:?}");
        }
        assert!(!unchecked(b""));
        assert!(!unchecked(b"a.md\0a.md\0"));
        assert!(!unchecked(b":100644 100644 aa bb M\0"));
    }
}
