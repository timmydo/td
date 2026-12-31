//! A past state of main is the first part of main's pack, so its verified
//! index is cut from main's instead of verified again (DESIGN.md, "Verified
//! snapshot indexes").
use super::*;

/// A head's files as pinned, and the size of its whole pack.
type Pinned = (Snapshot, u64);

/// Whether the entries of `now` begin with all those of `past`. Files of the
/// same digest are the same. A checkpoint copied the others, so their bytes
/// are compared. It keeps the seed, so without a first file in common
/// nothing is read.
fn begins(
    (now, (whole, size)): (&Head, &Pinned),
    (past, (start, length)): (&Head, &Pinned),
) -> Result<bool, Failure> {
    if length > size {
        return Ok(false);
    }
    let packs = whole.root.packs().iter().chain(&now.parts);
    let past = start.root.packs().iter().chain(&past.parts);
    let shared = packs.zip(past).take_while(|(a, b)| a == b).count();
    if shared == 0 {
        return Ok(false);
    }
    let files = start.bodies.0.iter().rev().take(shared);
    let mut at = 12 + files.map(io::Take::limit).sum::<u64>() as usize;
    let end = (*length as usize).checked_sub(start.width);
    let end = end.ok_or_else(invalid)?;
    let (mut a, mut b) = ([0; 65536], [0; 65536]);
    while at < end {
        let n = a.len().min(end - at);
        let a = a.get_mut(..n).ok_or_else(invalid)?;
        let b = b.get_mut(..n).ok_or_else(invalid)?;
        whole.read_entries(at, a, true)?;
        start.read_entries(at, b, true)?;
        crate::meter::read(2 * n);
        if a != b {
            return Ok(false);
        }
        at += n;
    }
    Ok(true)
}

impl Objects {
    /// The verified index of `past`, a state that the ref `name` was in
    /// before `now`: the one kept for it, else cut from that of `now`. None
    /// if the pack of `now` does not begin with that of `past` or has no
    /// index at hand.
    pub(in crate::repository) fn cut_back(
        &self,
        admission: &impl Reservations,
        name: &str,
        now: &Head,
        past: &Head,
    ) -> Result<Option<pack::CachedIndex>, Failure> {
        let start = self.pin(admission, past, pack::MAX_SNAPSHOT)?;
        let kept = match slot(past, name, &start.0) {
            Slot::Branch(name) => Slot::Past(name),
            slot => slot,
        };
        if let Some(index) = self.stored(admission, kept, &start.0)? {
            return Ok(Some(index));
        }
        let whole = self.pin(admission, now, pack::MAX_SNAPSHOT)?;
        if !timed("compare-past", || begins((now, &whole), (past, &start)))? {
            return Ok(None);
        }
        let Some(index) = self.cache(admission, now, name, &whole.0)? else {
            return Ok(None);
        };
        Ok(timed("cut-index", || {
            index.cut_back(
                admission,
                (now.id, &whole.0.prefix, whole.1 as usize),
                (past.id, &start.0.prefix, start.1 as usize),
                start.0.binding,
                hash,
            )
        })?)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_fs::TempDir;

    #[test]
    fn a_past_pack_has_a_kept_index_or_begins_the_current_one() {
        let dir = TempDir::new("forge-past").unwrap();
        let objects = Objects {
            packs: File::open(dir.path()).unwrap(),
            root: File::open(dir.path()).unwrap(),
        };
        let id = "0101010101010101010101010101010101010101";
        let tip = td_git::Tip::from_ref(Format::Sha1, id, "refs/heads/main").unwrap();
        // Framing alone: no byte of these is an object.
        let save = |entries: &[u8]| {
            let count = (entries.len() as u32).to_be_bytes();
            let mut bytes = [b"PACK\0\0\0\x02".as_slice(), &count, entries].concat();
            bytes.extend_from_slice(hash(Format::Sha1, &bytes).as_bytes());
            objects.store_verified(tip, &bytes).ok().unwrap().1.digest
        };
        let a = td_alloc::Alloc::UNLIMITED;
        let state = |packs: &[&[u8]]| {
            let (seed, parts) = packs.split_first().unwrap();
            let head = Head {
                integrated: None,
                id: Id::Sha1([1; 20]),
                digest: save(seed),
                series: 0,
                parts: parts.iter().map(|p| save(p)).collect(),
                bases: vec![Id::Sha1([1; 20]); parts.len()],
                unlanded: false,
            };
            let pinned = objects.pin(&a, &head, pack::MAX_SNAPSHOT).ok().unwrap();
            (head, pinned)
        };
        // More than one step of the comparison.
        let long: Vec<u8> = (0..150_000u32).map(|n| (n % 251) as u8).collect();
        let mut other = long.clone();
        *other.last_mut().unwrap() ^= 1;
        let one = [&[1, 2], long.as_slice(), &[3]].concat();
        let (now, whole) = state(&[&[0], &one, &[4]]);
        for (why, past, expected) in [
            ("itself", &[&[0], one.as_slice(), &[4]][..], true),
            ("the seed", &[&[0]], true),
            ("copied packs", &[&[0], &[1], &[2], &long], true),
            (
                "across a part",
                &[&[0], &[1], &[2], &long, &[3], &[4]],
                true,
            ),
            ("another order", &[&[0], &[2], &[1], &long], false),
            ("another last byte", &[&[0], &[1], &[2], &other], false),
            ("another seed", &[&[9], &one], false),
            ("no shared seed", &[&[0, 1], &[2], &long], false),
            ("a longer pack", &[&[0], &one, &[4], &[5]], false),
        ] {
            let (past, start) = state(past);
            let found = begins((&now, &whole), (&past, &start));
            assert_eq!(found.ok(), Some(expected), "{why}");
        }

        // An index kept for exactly this state is used without a comparison.
        let main = integrate::MAIN;
        let (past, start) = state(&[&[0], &[1]]);
        let (other, _) = state(&[&[9]]);
        let index = |past: &Head| {
            let found = objects.cut_back(&a, main, &other, past).ok().unwrap();
            found.map(|index| index.bytes)
        };
        assert_eq!(index(&past), None);
        let kept = [b"tdgit\0\0\x04".as_slice(), &start.0.binding].concat();
        objects.save_index(Slot::Past(main), &kept).unwrap();
        assert_eq!(index(&past), Some(kept));
        assert_eq!(index(&state(&[&[0], &[2]]).0), None);
    }
}
