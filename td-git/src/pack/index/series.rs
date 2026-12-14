//! Read an entire linear submission before presenting its first record.
use super::*;
use crate::object::Commit;

const MAX_COMMITS: usize = 1024;
const MAX_BODIES: usize = 16 << 20;

/// Exact Git commit bytes, including all headers and the original message.
#[derive(Debug)]
pub struct Revision {
    pub id: Id,
    pub body: Vec<u8>,
}

impl<A: Reservations, H: Fn(Format, &[u8]) -> Id> Reader<'_, A, H> {
    /// Append (base, tip] in replay order, refusing to omit merge parents.
    /// Leave the original records intact on failure.
    pub fn series(&mut self, base: Id, output: &mut Vec<Revision>) -> Result<(), Error> {
        self.range(base, output, |id, _, body| Revision { id, body })?;
        Ok(())
    }

    // Project each checked commit while its body is live. A path
    // comparison needs only the IDs and the starting tree.
    pub(super) fn range<T>(
        &mut self,
        base: Id,
        output: &mut Vec<T>,
        project: impl Fn(Id, Id, Vec<u8>) -> T,
    ) -> Result<Id, Error> {
        if base == self.tip {
            return Ok(self.root);
        }
        let tree = self.commit_tree(base)?;
        collect(
            self.admission,
            self.format,
            (self.tip, base),
            |id| self.lookup(id, Kind::Commit),
            project,
            output,
            (MAX_COMMITS, MAX_BODIES),
        )?;
        Ok(tree)
    }
}

fn collect<T>(
    admission: &impl Reservations,
    format: Format,
    (mut id, base): (Id, Id),
    mut read: impl FnMut(Id) -> Result<Vec<u8>, Error>,
    project: impl Fn(Id, Id, Vec<u8>) -> T,
    output: &mut Vec<T>,
    (mut count, mut bytes): (usize, usize),
) -> Result<(), Error> {
    let start = output.len();
    let result = (|| {
        while id != base {
            count = count.checked_sub(1).ok_or(Error::Limit)?;
            let body = read(id)?;
            bytes = bytes.checked_sub(body.len()).ok_or(Error::Limit)?;
            let (tree, parent) = linear_commit(format, &body)?;
            let parent = parent.ok_or(Error::NonLinear)?;
            push_in(admission, output, project(id, tree, body))?;
            id = parent;
        }
        output.get_mut(start..).ok_or(Error::Index)?.reverse();
        Ok(())
    })();
    if result.is_err() {
        output.truncate(start);
    }
    result
}

pub(super) fn linear_commit(format: Format, body: &[u8]) -> Result<(Id, Option<Id>), Error> {
    let commit = Commit::parse(format, body).ok_or(Error::Malformed(Kind::Commit))?;
    let mut parents = commit.parents();
    let parent = parents.next();
    if parents.next().is_some() {
        return Err(Error::NonLinear);
    }
    Ok((commit.tree, parent))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    use crate::pack::tests::{pack, whole, TIP};

    fn id(n: u8) -> Id {
        Id::Sha1([n; 20])
    }

    fn body(n: u8, merge: bool) -> Vec<u8> {
        let mut text = format!("tree {}\n", id(4));
        if n != 3 {
            text.push_str(&format!("parent {}\n", id(n + 1)));
        }
        if n == 1 && merge {
            text.push_str(&format!("parent {}\n", id(3)));
        }
        text.push_str("author A <a> 1 +0000\ncommitter B <b> 2 +0000\ngpgsig header\n continuation\n\nmessage\n");
        let mut data = text.into_bytes();
        data.extend([255, 0, n]);
        data
    }

    fn fixture(merge: bool) -> Vec<u8> {
        let mut data = Vec::new();
        for n in 1..=3 {
            whole(&mut data, 1, &body(n, merge));
        }
        whole(&mut data, 2, b"");
        pack(4, &data)
    }

    fn digest(_: Format, data: &[u8]) -> Id {
        if data.starts_with(b"commit ") {
            id(*data.last().unwrap())
        } else if data.starts_with(b"tree ") {
            id(4)
        } else {
            id(9)
        }
    }

    #[test]
    fn exact_limits_and_incomplete_series() {
        let bytes = body(1, false).len() + body(2, false).len();
        let run = |count, bytes| {
            let a = Alloc::UNLIMITED;
            let mut rows = Vec::new();
            collect(
                &a,
                Format::Sha1,
                (id(1), id(3)),
                |n| Ok(body(if n == id(1) { 1 } else { 2 }, false)),
                |id, tree, _| (id, tree),
                &mut rows,
                (count, bytes),
            )
        };
        assert_eq!(run(2, bytes), Ok(()));
        assert_eq!(run(1, bytes), Err(Error::Limit));
        assert_eq!(run(2, bytes - 1), Err(Error::Limit));
        assert_eq!(
            linear_commit(Format::Sha1, b"broken"),
            Err(Error::Malformed(Kind::Commit))
        );
        assert_eq!(
            linear_commit(Format::Sha1, &body(3, false)),
            Ok((id(4), None))
        );
    }

    #[test]
    fn reader_diff_series_orders_ids_and_preserves_prefix() {
        let full = fixture(false);
        let expected = format!("*{}\0{}\0", id(2), id(1));
        let a = Alloc::UNLIMITED;
        let first = (0..128).find(|&n| {
            let budget = Alloc::new(n);
            let mut reader = TIP.reader(&a, &full, None, digest).unwrap();
            reader.admission = &budget;
            let mut out = vec![42];
            match reader.diff_series(id(3), &mut out) {
                Err(Error::Allocation) => {
                    assert_eq!(out, [42]);
                    false
                }
                other => {
                    other.unwrap();
                    assert_eq!(out, expected.as_bytes());
                    true
                }
            }
        });
        assert!(first.is_some_and(|n| n > 0));
        let merge = fixture(true);
        let mut reader = TIP.reader(&a, &merge, None, digest).unwrap();
        let mut out = vec![42];
        assert_eq!(reader.diff_series(id(1), &mut out), Ok(()));
        assert_eq!(reader.diff_series(id(4), &mut out), Err(Error::WrongKind));
        assert_eq!(reader.diff_series(id(5), &mut out), Err(Error::Missing));
        assert_eq!(reader.diff_series(id(3), &mut out), Err(Error::NonLinear));
        reader.work.remaining = 0;
        assert_eq!(reader.diff_series(id(3), &mut out), Err(Error::Limit));
        assert_eq!(out, [42]);
    }

    #[test]
    fn single_commit_diff_covers_an_empty_root_and_rejects_merges() {
        let a = Alloc::UNLIMITED;
        let full = fixture(true);
        let mut reader = TIP.reader(&a, &full, None, digest).unwrap();
        let mut out = vec![42];
        assert_eq!(reader.diff_commit(id(3), &mut out), Ok(()));
        assert_eq!(reader.diff_commit(id(2), &mut out), Ok(()));
        assert_eq!(reader.diff_commit(id(1), &mut out), Err(Error::NonLinear));
        assert_eq!(reader.diff_commit(id(4), &mut out), Err(Error::WrongKind));
        assert_eq!(out, [42]);

        let denied = Alloc::new(0);
        assert_eq!(
            collect(
                &denied,
                Format::Sha1,
                (id(3), id(1)),
                |_| Ok(body(3, false)),
                |id, tree, _| (id, tree),
                &mut Vec::new(),
                (1, MAX_BODIES)
            ),
            Err(Error::NonLinear)
        );
    }

    #[test]
    fn reader_keeps_prior_records_under_refusal_and_rejects_merges() {
        let full = fixture(false);
        let first = (0..256).find(|&n| {
            let a = Alloc::new(n);
            let mut rows = vec![Revision {
                id: id(8),
                body: vec![42],
            }];
            let result = TIP
                .reader(&a, &full, None, digest)
                .and_then(|mut reader| reader.series(id(3), &mut rows));
            let (first, rest) = rows.split_first().unwrap();
            assert_eq!(first.id, id(8));
            assert_eq!(first.body, [42]);
            if result == Err(Error::Allocation) {
                assert!(rest.is_empty());
                return false;
            }
            result.unwrap();
            let [one, two]: &[Revision; 2] = rest.try_into().unwrap();
            assert_eq!((one.id, &one.body), (id(2), &body(2, false)));
            assert_eq!((two.id, &two.body), (id(1), &body(1, false)));
            true
        });
        assert!(first.is_some_and(|n| n > 0));

        let a = Alloc::UNLIMITED;
        let merge = fixture(true);
        let mut reader = TIP.reader(&a, &merge, None, digest).unwrap();
        let mut out = Vec::new();
        assert_eq!(reader.series(id(1), &mut out), Ok(()));
        assert_eq!(reader.series(id(4), &mut out), Err(Error::WrongKind));
        assert_eq!(reader.series(id(5), &mut out), Err(Error::Missing));
        assert_eq!(reader.series(id(3), &mut out), Err(Error::NonLinear));
        reader.work.remaining = 0;
        assert_eq!(reader.series(id(3), &mut out), Err(Error::Limit));
        assert!(out.is_empty());
    }
}
