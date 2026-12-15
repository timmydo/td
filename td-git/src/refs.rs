//! Check direct branch transactions against a sorted snapshot.
use crate::{pack::Id, Format};
use td_alloc::{push_in, string_in, Reservations};
use td_std::{string::String, vec::Vec};

pub const MAX_CHANGES: usize = 16;
pub const MAX_BRANCHES: usize = 1024;

pub fn valid_branch(reference: &str) -> bool {
    let Some(branch) = reference.strip_prefix("refs/heads/") else {
        return false;
    };
    branch.len() <= 200
        // Clone reserves refs/remotes/<remote>/HEAD for its symref.
        && branch.split('/').next() != Some("HEAD")
        && !branch.contains("..")
        && branch.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with(['.', '-'])
                && !part.ends_with('.')
                && !part.ends_with(".lock")
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        })
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Error {
    Invalid,
    Duplicate,
    Stale,
    Conflict,
    Limit,
    Allocation,
}

impl From<td_alloc::Error> for Error {
    fn from(_: td_alloc::Error) -> Self {
        Self::Allocation
    }
}

#[derive(Clone, Copy)]
pub struct Change<'a, T> {
    pub name: &'a str,
    pub old: Option<Id>,
    pub new: Option<T>,
}

struct Branch {
    pub name: String,
    pub id: Id,
}

pub struct Table {
    format: Format,
    branches: Vec<Branch>,
}

/// True for a directory/file conflict between different names.
pub fn conflicts(a: &str, b: &str) -> bool {
    let (short, long) = if a.len() < b.len() { (a, b) } else { (b, a) };
    long.strip_prefix(short)
        .is_some_and(|rest| rest.starts_with('/'))
}

impl Table {
    pub fn new(format: Format) -> Self {
        Self {
            format,
            branches: Vec::new(),
        }
    }

    fn get(&self, name: &str) -> Option<&Branch> {
        let index = self
            .branches
            .binary_search_by(|b| b.name.as_str().cmp(name))
            .ok()?;
        self.branches.get(index)
    }

    /// Check every lease against the same original state. Check name
    /// conflicts against the final namespace, including simultaneous deletes.
    pub fn preflight<U>(&self, changes: &[Change<'_, U>]) -> Result<(), Error> {
        if changes.is_empty() || changes.len() > MAX_CHANGES {
            return Err(Error::Limit);
        }
        let mut count = self.branches.len();
        for (i, change) in changes.iter().enumerate() {
            if !valid_branch(change.name)
                || (change.new.is_none() && change.old.is_none())
                || change.old.is_some_and(|id| !self.valid(id))
            {
                return Err(Error::Invalid);
            }
            if changes
                .iter()
                .take(i)
                .any(|other| other.name == change.name)
            {
                return Err(Error::Duplicate);
            }
            if self.get(change.name).map(|b| b.id) != change.old {
                return Err(Error::Stale);
            }
            if change.new.is_none() {
                count -= 1;
                continue;
            }
            count += usize::from(change.old.is_none());
            if changes
                .iter()
                .take(i)
                .any(|c| c.new.is_some() && conflicts(c.name, change.name))
                || self.branches.iter().any(|b| {
                    conflicts(&b.name, change.name)
                        && !changes.iter().any(|c| c.name == b.name && c.new.is_none())
                })
            {
                return Err(Error::Conflict);
            }
        }
        if count > MAX_BRANCHES {
            return Err(Error::Limit);
        }
        Ok(())
    }

    fn valid(&self, id: Id) -> bool {
        id.as_bytes().len() == self.format.width() && id.as_bytes().iter().any(|b| *b != 0)
    }

    /// Repeat the preflight and check the resolved targets at publication.
    pub fn check<T: Copy>(&self, changes: &[Change<'_, (Id, T)>]) -> Result<(), Error> {
        self.preflight(changes)?;
        if changes.iter().any(|c| {
            c.new
                .is_some_and(|(id, _)| !self.valid(id) || Some(id) == c.old)
        }) {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    /// Accept one row in bytewise branch order from a consistent snapshot.
    pub fn load(&mut self, admission: &impl Reservations, name: &str, id: Id) -> Result<(), Error> {
        if self.branches.len() >= MAX_BRANCHES {
            return Err(Error::Limit);
        }
        if !valid_branch(name)
            || !self.valid(id)
            || self
                .branches
                .last()
                .is_some_and(|b| b.name.as_str() >= name)
        {
            return Err(Error::Invalid);
        }
        for (i, _) in name.match_indices('/') {
            let prefix = name.get(..i).ok_or(Error::Invalid)?;
            if self.get(prefix).is_some() {
                return Err(Error::Conflict);
            }
        }
        let name = string_in(admission, name)?;
        Ok(push_in(admission, &mut self.branches, Branch { name, id })?)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;
    const A: &str = "refs/heads/work";
    const B: &str = "refs/heads/work/task";
    const C: &str = "refs/heads/work.txt";
    fn id(n: u8) -> Id {
        Id::Sha1([n; 20])
    }
    fn edit(name: &str, old: u8, new: u8) -> Change<'_, (Id, ())> {
        Change {
            name,
            old: (old != 0).then_some(id(old)),
            new: (new != 0).then_some((id(new), ())),
        }
    }
    #[test]
    fn leases_and_final_namespace() {
        let a = Alloc::UNLIMITED;
        let mut refs = Table::new(Format::Sha1);
        for n in 0..2 {
            assert_eq!(refs.load(&Alloc::new(n), A, id(1)), Err(Error::Allocation));
        }
        refs.load(&a, A, id(1)).unwrap();
        refs.load(&a, C, id(2)).unwrap();
        assert_eq!(refs.load(&a, B, id(3)), Err(Error::Conflict));
        assert_eq!(refs.load(&a, A, id(3)), Err(Error::Invalid));
        for (edits, error) in [
            (&[][..], Error::Limit),
            (&[edit(A, 1, 3), edit(C, 9, 0)], Error::Stale),
            (&[edit(A, 1, 0), edit(A, 1, 3)], Error::Duplicate),
            (&[edit(B, 0, 3)], Error::Conflict),
            (&[edit(A, 1, 1)], Error::Invalid),
            (&[edit(B, 0, 0)], Error::Invalid),
            (&[edit("refs/heads/../x", 0, 1)], Error::Invalid),
            (&[edit("refs/tags/a", 0, 1)], Error::Invalid),
            (&[edit(C, 2, 0); MAX_CHANGES + 1], Error::Limit),
        ] {
            assert_eq!(refs.check(edits), Err(error));
        }
        refs.check(&[edit(B, 0, 3), edit(A, 1, 0)]).unwrap();
        assert_eq!(
            Table::new(Format::Sha256).check(&[edit(A, 0, 1)]),
            Err(Error::Invalid)
        );
        assert_eq!(
            Table::new(Format::Sha1).check(&[edit(A, 0, 1), edit(B, 0, 1)]),
            Err(Error::Conflict)
        );
    }
    #[test]
    fn full_table_admits_replacements() {
        let a = Alloc::UNLIMITED;
        let mut refs = Table::new(Format::Sha1);
        for i in 1..MAX_BRANCHES {
            refs.load(&a, &format!("refs/heads/{i:04}"), id(1)).unwrap();
        }
        refs.load(&a, A, id(1)).unwrap();
        assert_eq!(refs.check(&[edit(C, 0, 1)]), Err(Error::Limit));
        refs.check(&[edit(A, 1, 0), edit(B, 0, 3)]).unwrap();
    }
}
