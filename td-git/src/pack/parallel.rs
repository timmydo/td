//! Disjoint offset-delta trees share one pack's reconstruction budget.
use super::*;

pub const MAX_WORKERS: usize = 8;

/// The caller owns thread creation. Return only after every job has
/// completed once, or report failure. One worker selects serial resolution.
pub trait Workers {
    fn parallelism(&self, pack_bytes: usize) -> usize;
    fn run<T: Send>(&self, jobs: &mut [T], work: impl Fn(&mut T) + Sync) -> Result<(), Error>;
}

/// Keep the checked bytes and hash function paired with their object table.
pub struct Verified<'a, H> {
    branch: Tip<'a>,
    pack: &'a [u8],
    hash: H,
    objects: Vec<Object>,
}

impl<H: Fn(Format, &[u8]) -> Id> Verified<'_, H> {
    pub fn objects(&self) -> &[Object] {
        &self.objects
    }

    pub fn encode_index(&self, admission: &impl Reservations) -> Result<Vec<u8>, Error> {
        self.branch
            .encode_index(admission, self.pack, &self.hash, &self.objects)
    }
}

impl<'a> Tip<'a> {
    /// Check a complete snapshot with caller-supplied scheduling. The
    /// same global graph and duplicate checks run after all jobs finish.
    pub fn verify_with<H: Fn(Format, &[u8]) -> Id + Sync>(
        self,
        admission: &(impl Reservations + Sync),
        pack: &'a [u8],
        hash: H,
        workers: &impl Workers,
    ) -> Result<Verified<'a, H>, Error> {
        let section = self.section(pack, Most::of(self.allowance), &hash)?;
        let (_, objects, _) =
            self.resolve_complete(admission, section, pack.len(), &hash, workers)?;
        Ok(Verified {
            branch: self,
            pack,
            hash,
            objects,
        })
    }

    /// Verify the same closure without computing CRCs for Git's v2 index.
    pub fn snapshot_index_with(
        self,
        admission: &(impl Reservations + Sync),
        pack: &[u8],
        hash: impl Fn(Format, &[u8]) -> Id + Sync,
        workers: &impl Workers,
    ) -> Result<SnapshotIndex, Error> {
        let section = self
            .section(pack, Most::of(self.allowance), &hash)?
            .private();
        let (tip, objects, limits) =
            self.resolve_complete(admission, section, pack.len(), &hash, workers)?;
        Self::collect_index(admission, tip, limits, objects)
    }

    fn resolve_complete(
        self,
        admission: &(impl Reservations + Sync),
        section: Section<'_>,
        size: usize,
        hash: &(impl Fn(Format, &[u8]) -> Id + Sync),
        workers: &impl Workers,
    ) -> Result<(Id, Vec<Object>, Limits), Error> {
        let tip = Id::from_hex(self.format, self.id).ok_or(Error::Tip)?;
        let budget = Budget::of(self.allowance);
        let mut limits = Limits::default();
        let mut graph = graph::Graph::new(0, budget.links);
        let (mut resolver, entries) = Resolver::prepare(
            admission,
            self.format,
            section,
            hash,
            Some(&mut graph),
            None,
            budget,
        )?;
        let blobs_done = resolver.blobs(&entries, workers, workers.parallelism(size))?;
        let objects = resolver.finish(&entries, None, blobs_done)?;
        limits.links = graph.link_count();
        graph.check(admission, tip, None)?;
        Ok((tip, objects, limits))
    }
}

struct Family {
    root: usize,
    bytes: u64,
    count: usize,
}

// OFS edges point strictly backward to a unique parent. Walk each
// reachable edge once, reading only the two size fields of each delta.
// The peak counts the live chain, the result and its inflated program.
impl Family {
    fn measure(
        &mut self,
        entries: &[Entry],
        parent: &Entry,
        len: usize,
        depth: u8,
        live: usize,
        peak: &mut usize,
    ) -> Result<(), Error> {
        self.bytes += len as u64;
        self.count += 1;
        *peak = (*peak).max(live);
        for child in children(entries, Base::Offset(parent.offset))? {
            if depth == MAX_DEPTH {
                return Err(Error::Exceeds(Bound::Depth));
            }
            let n = child.target(len)?;
            let next = live
                .checked_add(n)
                .filter(|&x| x <= MAX_CHAIN_BYTES)
                .ok_or(Error::Exceeds(Bound::Chain))?;
            *peak = (*peak).max(next.saturating_add(child.inflated));
            self.measure(entries, child, n, depth + 1, next, peak)?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Job {
    roots: Vec<usize>,
    bytes: u64,
    count: usize,
    result: Option<Result<Vec<Object>, Error>>,
}

impl Job {
    fn resolve(
        &self,
        admission: &impl Reservations,
        format: Format,
        hash: &impl Fn(Format, &[u8]) -> Id,
        entries: &[Entry],
        section: Input<'_>,
    ) -> Result<Vec<Object>, Error> {
        let mut resolver = Resolver {
            admission,
            graph: None,
            format,
            hash,
            scratch: Vec::new(),
            objects: with_capacity_in(admission, self.count)?,
            remaining: self.bytes,
            split: 12,
            section,
            // Only offset deltas reach this path: each entry has one parent.
            visited: Vec::new(),
        };
        for &root in &self.roots {
            resolver.visit(entries, root, Kind::Blob, None, 0, MAX_CHAIN_BYTES)?;
        }
        if resolver.remaining != 0 || resolver.objects.len() != self.count {
            return Err(Error::Delta);
        }
        Ok(resolver.objects)
    }
}

// Bound both live delta results and retained whole-object hash
// buffers across all jobs, even when their peaks coincide. A job holds
// its root's body and that body's hash input.
fn concurrency(requested: usize, roots: usize, peak: usize, scratch: usize) -> usize {
    requested
        .min(MAX_WORKERS)
        .min(roots)
        .min(MAX_CHAIN_BYTES / peak.max(1))
        .min(MAX_OBJECT / scratch.saturating_mul(2).max(1))
}

impl<A: Reservations + Sync, H: Fn(Format, &[u8]) -> Id + Sync> Resolver<'_, A, H> {
    fn blobs(
        &mut self,
        entries: &[Entry],
        workers: &impl Workers,
        requested: usize,
    ) -> Result<bool, Error> {
        if requested < 2
            || entries
                .last()
                .is_some_and(|e| matches!(e.base, Base::Reference(_)))
        {
            return Ok(false);
        }
        let roots = child_positions(entries, Base::Whole(Kind::Blob));
        let mut families = Vec::new();
        let mut peak = 0;
        let mut scratch = 0;
        let mut remaining = self.remaining;
        for root in roots {
            let mut family = Family {
                root,
                bytes: 0,
                count: 0,
            };
            let entry = entries.get(root).ok_or(Error::Index)?;
            let len = entry.target(0)?;
            scratch = scratch.max(len);
            family.measure(entries, entry, len, 0, 0, &mut peak)?;
            remaining = remaining
                .checked_sub(family.bytes)
                .ok_or(Error::Exceeds(Bound::Reconstructed))?;
            push_in(self.admission, &mut families, family)?;
        }
        let n = concurrency(requested, families.len(), peak, scratch);
        if n < 2 {
            return Ok(false);
        }
        let mut slots: [Job; MAX_WORKERS] = core::array::from_fn(|_| Job::default());
        let jobs = slots.get_mut(..n).ok_or(Error::Worker)?;
        families.sort_unstable_by_key(|f| core::cmp::Reverse(f.bytes));
        for family in families {
            let job = jobs
                .iter_mut()
                .min_by_key(|j| (j.bytes, j.count))
                .ok_or(Error::Worker)?;
            push_in(self.admission, &mut job.roots, family.root)?;
            job.bytes += family.bytes;
            job.count += family.count;
        }
        let (admission, format, hash) = (self.admission, self.format, &self.hash);
        let section = self.section;
        workers.run(jobs, |job| {
            if job.result.is_none() {
                job.result = Some(job.resolve(admission, format, hash, entries, section));
            }
        })?;
        // A graph reservation must not mask a failed or missing job.
        for job in jobs.iter() {
            match &job.result {
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(*e),
                None => return Err(Error::Worker),
            }
        }
        let graph = self.graph.as_mut().ok_or(Error::Worker)?;
        for job in jobs {
            for object in job.result.take().ok_or(Error::Worker)?? {
                // Blobs have no outgoing links. Their bodies can already
                // have been released by the worker.
                graph.record(admission, format, object.id, Kind::Blob, &[])?;
                push_in(admission, &mut self.objects, object)?;
            }
        }
        self.remaining = remaining;
        Ok(true)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::pack::tests::{pack, whole, TIP};
    use core::cell::Cell;
    use td_alloc::Alloc;

    #[derive(Default)]
    struct Reverse {
        jobs: Cell<usize>,
        skip: usize,
        repeat: bool,
        fail: bool,
    }

    impl Workers for Reverse {
        fn parallelism(&self, _: usize) -> usize {
            usize::MAX
        }

        fn run<T: Send>(&self, jobs: &mut [T], work: impl Fn(&mut T) + Sync) -> Result<(), Error> {
            self.jobs.set(jobs.len());
            for job in jobs.iter_mut().rev().skip(self.skip) {
                work(job);
                if self.repeat {
                    work(job);
                }
            }
            if self.fail {
                return Err(Error::Worker);
            }
            Ok(())
        }
    }

    fn digest(_: Format, data: &[u8]) -> Id {
        Id::Sha1(
            [match data {
                b"blob 1\0a" => 3,
                b"blob 2\0ab" => 4,
                b"blob 1\0x" => 5,
                _ if data.starts_with(b"commit ") => 1,
                _ if data.starts_with(b"tree ") => 2,
                _ => 9,
            }; 20],
        )
    }

    fn snapshot(reference: bool, include_base: bool, last: u8, copy: u8) -> Vec<u8> {
        let mut data = Vec::new();
        whole(
            &mut data,
            1,
            format!(
                "tree {}\nauthor T <a> 1 +0000\ncommitter T <a> 2 +0000\n\n",
                "02".repeat(20)
            )
            .as_bytes(),
        );
        let mut tree = Vec::new();
        for id in if include_base { 3..=5 } else { 4..=5 } {
            tree.extend(format!("100644 {id}\0").as_bytes());
            tree.extend([id; 20]);
        }
        whole(&mut data, 2, &tree);
        let start = data.len();
        whole(&mut data, 3, b"a");
        if reference {
            data.push(0x76);
            data.extend([3; 20]);
        } else {
            data.extend([0x66, u8::try_from(data.len() - start).unwrap()]);
        }
        data.extend(super::super::tests::stream(&[1, 2, 0x90, copy, 1, b'b']));
        whole(&mut data, 3, &[last]);
        pack(5, &data)
    }

    #[test]
    fn jobs_preserve_both_indexes_and_shared_admission() {
        let workers = Reverse::default();
        let input = snapshot(false, true, b'x', 1);
        let a = Alloc::UNLIMITED;
        let expected = TIP.index_pack(&a, &input, digest).unwrap();
        let verify = |a: &Alloc| TIP.verify_with(a, &input, digest, &workers);
        let checked = verify(&a).unwrap();
        assert_eq!(workers.jobs.get(), 2);
        assert_eq!(checked.objects().len(), 5);
        assert_eq!(checked.encode_index(&a).unwrap(), expected);
        let serial = TIP.snapshot_index(&a, &input, digest).unwrap();
        let private = |a: &Alloc| TIP.snapshot_index_with(a, &input, digest, &workers);
        let encode = |index: SnapshotIndex| index.encode(&a, &[7; 32], |_| [8; 32]).unwrap();
        let expected_index = encode(serial);
        workers.jobs.set(0);
        assert_eq!(expected_index, encode(private(&a).unwrap()));
        assert_eq!(workers.jobs.get(), 2);
        let success = (0..128).find(|&n| match private(&Alloc::new(n)) {
            Err(Error::Allocation) => false,
            result => {
                assert_eq!(encode(result.unwrap()), expected_index);
                true
            }
        });
        assert!(success.is_some_and(|n| n > 0));
        let success = (0..128).find(|&n| match verify(&Alloc::new(n)) {
            Err(Error::Allocation) => false,
            result => {
                assert_eq!(result.unwrap().encode_index(&a).unwrap(), expected);
                true
            }
        });
        assert!(success.is_some_and(|n| n > 0));
        workers.jobs.set(0);
        let referenced = snapshot(true, true, b'x', 1);
        TIP.verify_with(&a, &referenced, digest, &workers).unwrap();
        assert_eq!(workers.jobs.get(), 0);
    }

    #[test]
    fn scheduling_respects_both_live_limits_and_declared_sizes() {
        for n in 0..=MAX_WORKERS {
            assert_eq!(concurrency(n, 20, 0, 0), n);
        }
        assert_eq!(concurrency(20, 20, 0, 0), MAX_WORKERS);
        assert_eq!(concurrency(20, 2, 0, 0), 2);
        for (peak, scratch, n) in [
            (MAX_CHAIN_BYTES / 4, 0, 4),
            (0, MAX_OBJECT / 4, 2),
            (MAX_CHAIN_BYTES / 2 + 1, 0, 1),
            (0, MAX_OBJECT / 4 + 1, 1),
        ] {
            assert_eq!(concurrency(20, 20, peak, scratch), n);
        }
        let root = Entry::new(12, Base::Whole(Kind::Blob), vec![1], 0, false);
        let children = [Entry::new(30, Base::Offset(12), vec![1, 1, 1, 2], 0, false)];
        let measure = |len, depth, live| {
            let mut family = Family {
                root: 0,
                count: 0,
                bytes: 0,
            };
            let mut peak = 0;
            family
                .measure(&children, &root, len, depth, live, &mut peak)
                .map(|()| peak)
        };
        assert_eq!(measure(1, MAX_DEPTH, 0), Err(Error::Exceeds(Bound::Depth)));
        assert_eq!(
            measure(1, 0, MAX_CHAIN_BYTES),
            Err(Error::Exceeds(Bound::Chain))
        );
        assert_eq!(measure(2, 0, 0), Err(Error::Delta));
        // The child's one-byte result and its four-byte program.
        assert_eq!(measure(1, 0, 0), Ok(1 + 4));
    }

    #[test]
    fn global_checks_and_worker_failures_are_mandatory() {
        let a = Alloc::UNLIMITED;
        let workers = Reverse::default();
        for (input, err) in [
            (snapshot(false, false, b'x', 1), Error::Unreachable),
            (snapshot(false, true, b'a', 1), Error::Duplicate),
            (snapshot(false, true, b'x', 2), Error::Delta),
        ] {
            workers.jobs.set(0);
            assert_eq!(
                TIP.verify_with(&a, &input, digest, &workers).err(),
                Some(err)
            );
            assert_eq!(workers.jobs.get(), 2);
        }
        let input = snapshot(false, true, b'x', 1);
        let mut workers = Reverse {
            repeat: true,
            ..workers
        };
        use core::sync::atomic::{AtomicUsize, Ordering};
        let calls = AtomicUsize::new(0);
        TIP.verify_with(
            &a,
            &input,
            |format, data| {
                calls.fetch_add(1, Ordering::Relaxed);
                digest(format, data)
            },
            &workers,
        )
        .unwrap();
        assert_eq!(calls.into_inner(), 6);
        workers.fail = true;
        assert_eq!(
            TIP.verify_with(&a, &input, digest, &workers).err(),
            Some(Error::Worker)
        );
        let workers = Reverse {
            skip: 1,
            ..Reverse::default()
        };
        assert_eq!(
            TIP.verify_with(&a, &input, digest, &workers).err(),
            Some(Error::Worker)
        );

        let mut graph = graph::Graph::new(0, graph::MAX_LINKS);
        let (mut resolver, entries) = Resolver::prepare(
            &a,
            TIP.format,
            TIP.section(&input, Most::sent(), &digest).unwrap(),
            digest,
            Some(&mut graph),
            None,
            Budget::bounded(),
        )
        .unwrap();
        resolver.remaining = 3;
        assert_eq!(
            resolver.blobs(&entries, &workers, 2),
            Err(Error::Exceeds(Bound::Reconstructed))
        );
        resolver.remaining = 4;
        for n in 0..=1 {
            assert_eq!(resolver.blobs(&entries, &workers, n), Ok(false));
        }
        assert_eq!(resolver.blobs(&entries, &workers, 2), Err(Error::Worker));
        assert!(resolver.objects.is_empty());
    }
}
